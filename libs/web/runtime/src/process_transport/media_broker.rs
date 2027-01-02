#![forbid(unsafe_code)]
//! Host-resident media sessions for site processes, and the realtime WebAudio ring layout.
//!
//! A site process never decodes. It sends compressed packets, configuration and pacing as
//! compact `MediaHostCmd`s; the host's own decoder sessions (`HostServiceBundle::media_backend`)
//! decode them. Decoded pictures stay on the host: the site learns their metadata and a host
//! reference, and a `PutVideoFrame` naming that reference is resolved back to the host's frame
//! before it reaches the compositor. No decoded presentation byte crosses the boundary; the one
//! pixel copy is an explicit, accounted `MEDIA_READ_RGBA` readback.
//!
//! - Streams carry host-issued ids, never reused, and a revision. Every request names both: a
//!   stream the host does not know (or that belongs to another process or wire, which looks the
//!   same) or a stale revision answers `STATUS_RESYNC`, and the site creates, configures and
//!   feeds the stream again from a keyframe. A host decoder that closed is reopened with the
//!   stream's configuration under the next revision.
//! - A stream holds at most [`HELD_FRAMES`] pictures its site has not released (the 1080p NV12
//!   surface envelope). Past it a poll hands out nothing more and withdraws video credit, so the
//!   decoder throttles; a site that never releases stalls only itself.
//! - A stream ends with `MEDIA_CLOSE`, with its tab closing, or with its process. Each wire's
//!   streams register one cancel token in the link's registry, which both `CloseTab` and the
//!   link's stop cancel: teardown is pushed, never polled. Teardown clears the session's audio
//!   tap before it closes it.
//! - What a site lets go of without a request (a picture, a session dropped unclosed) rides the
//!   site channel as `MEDIA_DROP`, behind the events that named it, so a release never overtakes
//!   the frame that puts the picture. A host session's wake comes back as `MEDIA_WAKE`.
//!
//! The site process's end is [`install`]: a `MediaDecodeBackend` whose sessions queue what the
//! page feeds and send it, with one poll, on the page's turn.

use super::{invalid, Authority, Client, Packet, Port, Result, WireIn, WireOut, MAX_PACKET};
use crate::site_wire::codec::{self, VideoFramePacket};
use crate::{ProcessIncarnation, SiteError, WakeFn};
use makepad_web_net as net;
use makepad_web_types::media::{
    AudioClockSnapshot, AudioCodecConfig, AudioCodecKind, EncodedAudioPacket, EncodedVideoPacket, FrameLease, FrameRelease,
    MediaCodecSupport, MediaDecodeBackend, MediaDecodeError, MediaDecoderSession, VideoCodecConfig, VideoCodecKind,
    VideoColorMatrix, VideoColorPrimaries, VideoColorRange, VideoColorSpace, VideoColorTransfer, VideoFrameBacking,
    VideoFrameSurface, VideoHandle, VideoOrientation, VideoRotation,
};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;

pub(super) const MEDIA_CREATE: u8 = 32;
pub(super) const MEDIA_CONFIG: u8 = 33;
pub(super) const MEDIA_PUSH_VIDEO: u8 = 34;
pub(super) const MEDIA_PUSH_AUDIO: u8 = 35;
pub(super) const MEDIA_CONTROL: u8 = 36;
pub(super) const MEDIA_POLL: u8 = 37;
pub(super) const MEDIA_READ_RGBA: u8 = 38;
pub(super) const MEDIA_CLOSE: u8 = 39;
pub(super) const MEDIA_DECODE_AAC: u8 = 40;
/// Site channel, renderer to host: `(u8 tag, u64 id)` pairs, tag 0 a picture, 1 a stream.
pub(super) const MEDIA_DROP: u8 = 41;
/// Site channel, host to renderer: the stream id whose host session woke.
pub(super) const MEDIA_WAKE: u8 = 42;

/// The first byte of every reply.
const STATUS_OK: u8 = 0;
/// Create the stream again, configure it and feed it from a keyframe.
const STATUS_RESYNC: u8 = 1;
/// The host decoder failed; a message follows.
const STATUS_FAILED: u8 = 2;

/// The stream id under which a wire's media lifetime sits in the link's cancel registry. A
/// site never names it.
pub(super) const MEDIA_LIFETIME: u64 = u64::MAX;

/// Wakes the site page of `(wire, stream)`: the link forwards it as `MEDIA_WAKE`.
pub(super) type MediaWake = Arc<dyn Fn(u64, u64) + Send + Sync>;

/// Pictures a stream may hold on the host that its site has not released.
pub const HELD_FRAMES: usize = 16;

type Owner = (ProcessIncarnation, u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StreamRef {
    id: u64,
    revision: u32,
}

impl StreamRef {
    fn get(input: &mut WireIn<'_>) -> Result<Self> {
        Ok(Self { id: input.u64()?, revision: input.u32()? })
    }
}

#[derive(Clone, Debug, PartialEq)]
enum ControlOp {
    Flush { generation: u64, target_pts_ns: i64 },
    Playback { playing: bool, volume: f32, muted: bool, rate: f64 },
    EndVideo,
    EndAudio,
    /// The site dropped this picture; its host frame goes.
    Release(u64),
}

enum MediaHostCmd {
    Create { video_handle: u64 },
    ConfigVideo { stream: StreamRef, config_gen: u32, config: VideoCodecConfig },
    ConfigAudio { stream: StreamRef, config_gen: u32, config: AudioCodecConfig },
    PushVideo { stream: StreamRef, packets: Vec<EncodedVideoPacket> },
    PushAudio { stream: StreamRef, packets: Vec<EncodedAudioPacket> },
    Control { stream: StreamRef, ops: Vec<ControlOp> },
    Poll { stream: StreamRef },
    ReadRgba { stream: StreamRef, frame: u64 },
    Close { stream: StreamRef },
}

fn get_i64(input: &mut WireIn<'_>) -> Result<i64> {
    Ok(input.u64()? as i64)
}

fn get_f64(input: &mut WireIn<'_>) -> Result<f64> {
    Some(f64::from_bits(input.u64()?)).filter(|v| v.is_finite()).ok_or_else(invalid)
}

fn get_color(input: &mut WireIn<'_>) -> Result<VideoColorSpace> {
    let matrix = match input.u8()? {
        0 => VideoColorMatrix::Bt709,
        1 => VideoColorMatrix::Bt601,
        2 => VideoColorMatrix::Bt2020,
        _ => return Err(invalid()),
    };
    let range = match input.u8()? {
        0 => VideoColorRange::Limited,
        1 => VideoColorRange::Full,
        _ => return Err(invalid()),
    };
    let primaries = match input.u8()? {
        0 => VideoColorPrimaries::Bt709,
        1 => VideoColorPrimaries::Smpte170m,
        2 => VideoColorPrimaries::Bt470bg,
        3 => VideoColorPrimaries::Bt2020,
        _ => return Err(invalid()),
    };
    let transfer = match input.u8()? {
        0 => VideoColorTransfer::Sdr,
        1 => VideoColorTransfer::Pq,
        2 => VideoColorTransfer::Hlg,
        _ => return Err(invalid()),
    };
    Ok(VideoColorSpace { matrix, range, primaries, transfer })
}

fn get_video_config(input: &mut WireIn<'_>) -> Result<VideoCodecConfig> {
    let codec = match input.u8()? {
        0 => VideoCodecKind::H264,
        1 => VideoCodecKind::Hevc,
        2 => VideoCodecKind::Vp9,
        3 => VideoCodecKind::Av1,
        4 => VideoCodecKind::Vp8,
        _ => return Err(invalid()),
    };
    let (width, height) = (input.u32()?, input.u32()?);
    let rotation = match input.u8()? {
        0 => VideoRotation::Deg0,
        1 => VideoRotation::Deg90,
        2 => VideoRotation::Deg180,
        3 => VideoRotation::Deg270,
        _ => return Err(invalid()),
    };
    let orientation = VideoOrientation { rotation, mirrored: input.bool()? };
    let bit_depth = input.u8()?;
    let color = get_color(input)?;
    let extra_data = input.bytes()?.to_vec();
    let nal_length_size = input.u8()?;
    Ok(VideoCodecConfig { codec, width, height, orientation, bit_depth, color, extra_data, nal_length_size })
}

fn get_audio_config(input: &mut WireIn<'_>) -> Result<AudioCodecConfig> {
    let codec = match input.u8()? {
        0 => AudioCodecKind::Aac,
        1 => AudioCodecKind::Opus,
        2 => AudioCodecKind::Vorbis,
        3 => AudioCodecKind::Mp3,
        4 => AudioCodecKind::Flac,
        5 => AudioCodecKind::Pcm,
        _ => return Err(invalid()),
    };
    let (sample_rate, channels, pre_skip_frames) = (input.u32()?, input.u8()?, input.u32()?);
    let output_gain_q8 = input.u16()? as i16;
    let extra_data = input.bytes()?.to_vec();
    Ok(AudioCodecConfig { codec, sample_rate, channels, pre_skip_frames, output_gain_q8, extra_data })
}

fn get_clock(input: &mut WireIn<'_>) -> Result<Option<AudioClockSnapshot>> {
    if !input.bool()? { return Ok(None); }
    Ok(Some(AudioClockSnapshot {
        played_pts_ns: get_i64(input)?, host_time_ns: input.u64()?, buffered_frames: input.u32()?, generation: input.u64()?,
        drained_eos: input.bool()?,
    }))
}

fn put_ref(out: &mut WireOut, stream: StreamRef) { out.u64(stream.id).u32(stream.revision); }

fn put_video_config(out: &mut WireOut, c: &VideoCodecConfig) {
    out.u8(c.codec as u8).u32(c.width).u32(c.height).u8(c.orientation.rotation as u8).bool(c.orientation.mirrored)
        .u8(c.bit_depth).u8(c.color.matrix as u8).u8(c.color.range as u8).u8(c.color.primaries as u8)
        .u8(c.color.transfer as u8).bytes(&c.extra_data).u8(c.nal_length_size);
}

fn put_audio_config(out: &mut WireOut, c: &AudioCodecConfig) {
    out.u8(c.codec as u8).u32(c.sample_rate).u8(c.channels).u32(c.pre_skip_frames).u16(c.output_gain_q8 as u16).bytes(&c.extra_data);
}

fn put_video_packet(out: &mut WireOut, p: &EncodedVideoPacket) {
    out.u64(p.pts_ns as u64).u64(p.dts_ns as u64).u64(p.duration_ns as u64).bool(p.is_keyframe).u32(p.config_gen).bytes(&p.bytes);
}

fn put_audio_packet(out: &mut WireOut, p: &EncodedAudioPacket) {
    out.u64(p.pts_ns as u64).u64(p.duration_ns as u64).u64(p.discard_padding_ns as u64).u32(p.config_gen).bytes(&p.bytes);
}

fn put_op(out: &mut WireOut, op: &ControlOp) {
    match op {
        ControlOp::Flush { generation, target_pts_ns } => { out.u8(0).u64(*generation).u64(*target_pts_ns as u64); }
        ControlOp::Playback { playing, volume, muted, rate } => { out.u8(1).bool(*playing).f32(*volume).bool(*muted).u64(rate.to_bits()); }
        ControlOp::EndVideo => { out.u8(2); }
        ControlOp::EndAudio => { out.u8(3); }
        ControlOp::Release(frame) => { out.u8(4).u64(*frame); }
    }
}

fn put_clock(out: &mut WireOut, clock: Option<AudioClockSnapshot>) {
    match clock {
        Some(AudioClockSnapshot { played_pts_ns, host_time_ns, buffered_frames, generation, drained_eos }) => {
            out.bool(true).u64(played_pts_ns as u64).u64(host_time_ns).u32(buffered_frames).u64(generation).bool(drained_eos);
        }
        None => { out.bool(false); }
    }
}

/// The fixed bytes of one packet before its payload.
const VIDEO_PACKET_BYTES: usize = 8 * 3 + 1 + 4 + 4;
const AUDIO_PACKET_BYTES: usize = 8 * 3 + 4 + 4;

impl MediaHostCmd {
    fn decode(kind: u8, bytes: &[u8]) -> Result<Self> {
        let input = &mut WireIn::new(bytes);
        let cmd = match kind {
            MEDIA_CREATE => Self::Create { video_handle: input.u64()? },
            MEDIA_CONFIG => {
                let (stream, config_gen) = (StreamRef::get(input)?, input.u32()?);
                match input.u8()? {
                    0 => Self::ConfigVideo { stream, config_gen, config: get_video_config(input)? },
                    1 => Self::ConfigAudio { stream, config_gen, config: get_audio_config(input)? },
                    _ => return Err(invalid()),
                }
            }
            MEDIA_PUSH_VIDEO => {
                let stream = StreamRef::get(input)?;
                let n = input.count(VIDEO_PACKET_BYTES)?;
                let mut packets = Vec::with_capacity(n);
                for _ in 0..n {
                    let (pts_ns, dts_ns, duration_ns) = (get_i64(input)?, get_i64(input)?, get_i64(input)?);
                    let (is_keyframe, config_gen) = (input.bool()?, input.u32()?);
                    packets.push(EncodedVideoPacket { pts_ns, dts_ns, duration_ns, is_keyframe, config_gen, bytes: input.bytes()?.to_vec() });
                }
                Self::PushVideo { stream, packets }
            }
            MEDIA_PUSH_AUDIO => {
                let stream = StreamRef::get(input)?;
                let n = input.count(AUDIO_PACKET_BYTES)?;
                let mut packets = Vec::with_capacity(n);
                for _ in 0..n {
                    let (pts_ns, duration_ns, discard_padding_ns) = (get_i64(input)?, get_i64(input)?, get_i64(input)?);
                    let config_gen = input.u32()?;
                    packets.push(EncodedAudioPacket { pts_ns, duration_ns, discard_padding_ns, config_gen, bytes: input.bytes()?.to_vec() });
                }
                Self::PushAudio { stream, packets }
            }
            MEDIA_CONTROL => {
                let stream = StreamRef::get(input)?;
                let n = input.count(1)?;
                let mut ops = Vec::with_capacity(n);
                for _ in 0..n {
                    ops.push(match input.u8()? {
                        0 => ControlOp::Flush { generation: input.u64()?, target_pts_ns: get_i64(input)? },
                        1 => ControlOp::Playback { playing: input.bool()?, volume: input.f32()?, muted: input.bool()?, rate: get_f64(input)? },
                        2 => ControlOp::EndVideo,
                        3 => ControlOp::EndAudio,
                        4 => ControlOp::Release(input.u64()?),
                        _ => return Err(invalid()),
                    });
                }
                Self::Control { stream, ops }
            }
            MEDIA_POLL => Self::Poll { stream: StreamRef::get(input)? },
            MEDIA_READ_RGBA => Self::ReadRgba { stream: StreamRef::get(input)?, frame: input.u64()? },
            MEDIA_CLOSE => Self::Close { stream: StreamRef::get(input)? },
            // Site processes decode no audio files through the host.
            _ => return Err(invalid()),
        };
        input.end()?;
        Ok(cmd)
    }

    fn stream(&self) -> Option<StreamRef> {
        match self {
            Self::Create { .. } => None,
            Self::ConfigVideo { stream, .. } | Self::ConfigAudio { stream, .. } | Self::PushVideo { stream, .. }
            | Self::PushAudio { stream, .. } | Self::Control { stream, .. } | Self::Poll { stream }
            | Self::ReadRgba { stream, .. } | Self::Close { stream } => Some(*stream),
        }
    }
}

struct HostStream {
    revision: u32,
    video_handle: VideoHandle,
    session: Box<dyn MediaDecoderSession>,
    video_config: Option<(VideoCodecConfig, u32)>,
    audio_config: Option<(AudioCodecConfig, u32)>,
    /// Pictures decoded past [`HELD_FRAMES`], handed out as the site releases others.
    waiting: VecDeque<VideoFrameSurface>,
    /// The wake each decoder of the stream gets. It reaches the site once per poll at most.
    wake: WakeFn,
    /// Set by each poll, taken by the first wake after it.
    armed: Arc<AtomicBool>,
}

impl HostStream {
    /// Clears the session's audio tap and closes it.
    fn end(&mut self) {
        self.session.set_audio_tap(None);
        self.session.close();
        self.waiting.clear();
    }

    /// Video credit: room in the decoder and no picture held back for the site.
    fn wants_video(&self) -> bool { self.session.wants_video_input() && self.waiting.is_empty() }
}

struct StreamEntry {
    owner: Owner,
    /// Pictures handed out and not released.
    held: usize,
    stream: Arc<Mutex<HostStream>>,
}

struct HostFrame {
    owner: Owner,
    stream: u64,
    frame: VideoFrameSurface,
}

/// A wire's registration in its link's cancel registry.
struct WireLife {
    token: net::CancelToken,
    _listener: Arc<dyn Fn() + Send + Sync>,
}

#[derive(Default)]
struct Tables {
    /// Stream ids and frame references share one counter and are never reused.
    next_id: u64,
    streams: HashMap<u64, StreamEntry>,
    frames: HashMap<u64, HostFrame>,
    wires: HashMap<Owner, WireLife>,
    /// Pixels copied out by `MEDIA_READ_RGBA`, the one readback path.
    readback_bytes: u64,
}

impl Tables {
    fn issue(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }
}

/// Ends every stream of the owners `whose` picks and drops their host frames.
fn retire(tables: &Mutex<Tables>, whose: impl Fn(&Owner) -> bool) {
    let gone: Vec<_> = {
        let mut tables = tables.lock().unwrap();
        tables.wires.retain(|owner, _| !whose(owner));
        tables.frames.retain(|_, frame| !whose(&frame.owner));
        let ids: Vec<u64> = tables.streams.iter().filter(|(_, e)| whose(&e.owner)).map(|(&id, _)| id).collect();
        ids.iter().filter_map(|id| tables.streams.remove(id)).collect()
    };
    for entry in gone { entry.stream.lock().unwrap().end(); }
}

fn reply(status: u8, revision: u32) -> WireOut {
    let mut out = WireOut::default();
    out.u8(status).u32(revision);
    out
}

fn failed(error: MediaDecodeError) -> Result<Vec<u8>> {
    reply(STATUS_FAILED, 0).str(&error.to_string()).finish()
}

#[derive(Default)]
pub(super) struct Broker {
    tables: Arc<Mutex<Tables>>,
}

impl Broker {
    pub(super) fn request(&self, authority: &Authority, packet: Packet) -> Result<Vec<u8>> {
        let cmd = MediaHostCmd::decode(packet.kind, &packet.bytes)?;
        let owner = (authority.peer.process_incarnation, packet.id);
        self.watch_wire(authority, owner)?;
        let backend = authority.host.services.media_backend.as_ref().ok_or(SiteError::Disconnected)?;
        let Some(stream_ref) = cmd.stream() else {
            let MediaHostCmd::Create { video_handle } = cmd else { unreachable!() };
            let video_handle = VideoHandle(video_handle);
            // The id comes first: the stream's wake names it.
            let id = self.tables.lock().unwrap().issue();
            let armed = Arc::new(AtomicBool::new(true));
            let wake: WakeFn = {
                let (armed, media_wake) = (armed.clone(), authority.media_wake.clone());
                Arc::new(move || if armed.swap(false, Ordering::AcqRel) { media_wake(owner.1, id) })
            };
            let session = match backend.create_session(video_handle, wake.clone()) {
                Ok(session) => session,
                Err(error) => return failed(error),
            };
            // A reused mixer voice carries its own generation, which the page starts from.
            let clock = session.audio_clock();
            let stream = HostStream {
                revision: 1, video_handle, session, video_config: None, audio_config: None, waiting: VecDeque::new(), wake, armed,
            };
            self.tables.lock().unwrap().streams.insert(id, StreamEntry { owner, held: 0, stream: Arc::new(Mutex::new(stream)) });
            let mut out = reply(STATUS_OK, 1);
            out.u64(id);
            put_clock(&mut out, clock);
            return out.finish();
        };
        // Another process's or wire's stream answers exactly as an unknown one.
        let entry = self.tables.lock().unwrap().streams.get(&stream_ref.id)
            .filter(|entry| entry.owner == owner).map(|entry| entry.stream.clone());
        let Some(entry) = entry else { return reply(STATUS_RESYNC, 0).finish() };
        let mut stream = entry.lock().unwrap();
        if stream.revision != stream_ref.revision { return reply(STATUS_RESYNC, stream.revision).finish() }
        let revision = stream.revision;
        let result = match cmd {
            MediaHostCmd::Create { .. } => unreachable!(),
            MediaHostCmd::ConfigVideo { config, config_gen, .. } => {
                stream.video_config = Some((config.clone(), config_gen));
                stream.session.configure_video(config, config_gen).map(|()| reply(STATUS_OK, revision))
            }
            MediaHostCmd::ConfigAudio { config, config_gen, .. } => {
                stream.audio_config = Some((config.clone(), config_gen));
                stream.session.configure_audio(config, config_gen).map(|()| reply(STATUS_OK, revision))
            }
            MediaHostCmd::PushVideo { packets, .. } => Self::push(&mut stream, packets, HostStream::wants_video, |s, p| s.push_video(p)),
            MediaHostCmd::PushAudio { packets, .. } => {
                Self::push(&mut stream, packets, |s| s.session.wants_audio_input(), |s, p| s.push_audio(p))
            }
            MediaHostCmd::Control { ops, .. } => {
                for op in ops {
                    match op {
                        ControlOp::Flush { generation, target_pts_ns } => {
                            stream.session.flush(generation, target_pts_ns);
                            stream.waiting.clear();
                        }
                        ControlOp::Playback { playing, volume, muted, rate } => stream.session.set_playback_state(playing, volume, muted, rate),
                        ControlOp::EndVideo => stream.session.end_video_input(),
                        ControlOp::EndAudio => stream.session.end_audio_input(),
                        ControlOp::Release(frame) => self.release(owner, &[frame]),
                    }
                }
                Ok(reply(STATUS_OK, revision))
            }
            MediaHostCmd::Poll { .. } => self.poll(&mut stream, owner, stream_ref.id),
            MediaHostCmd::ReadRgba { frame, .. } => {
                let tables = self.tables.lock().unwrap();
                let held = tables.frames.get(&frame).filter(|f| f.owner == owner && f.stream == stream_ref.id).ok_or_else(invalid)?;
                let pixels = held.frame.lease.as_ref().and_then(|lease| lease.read_rgba8());
                drop(tables);
                let Some((width, height, rgba)) = pixels else { return failed(MediaDecodeError::DecodeFailed("the picture has no readback".into())) };
                let mut out = reply(STATUS_OK, revision);
                out.u32(width).u32(height).bytes(&rgba);
                let bytes = out.finish()?;
                self.tables.lock().unwrap().readback_bytes += rgba.len() as u64;
                return Ok(bytes);
            }
            MediaHostCmd::Close { .. } => {
                stream.end();
                drop(stream);
                let mut tables = self.tables.lock().unwrap();
                tables.streams.remove(&stream_ref.id);
                tables.frames.retain(|_, f| f.stream != stream_ref.id);
                return reply(STATUS_OK, stream_ref.revision).finish();
            }
        };
        match result {
            Ok(mut out) => out.finish(),
            Err(MediaDecodeError::Closed) => self.reopen(&mut stream, backend.as_ref()),
            Err(error) => failed(error),
        }
    }

    /// Feeds packets while the stream has credit; the reply counts those taken and gives the
    /// credit left.
    fn push<P>(stream: &mut HostStream, packets: Vec<P>, wants: impl Fn(&HostStream) -> bool,
        push: impl Fn(&mut dyn MediaDecoderSession, P) -> std::result::Result<(), MediaDecodeError>)
        -> std::result::Result<WireOut, MediaDecodeError>
    {
        let mut taken = 0u32;
        for packet in packets {
            if !wants(stream) { break; }
            push(stream.session.as_mut(), packet)?;
            taken += 1;
        }
        let mut out = reply(STATUS_OK, stream.revision);
        out.u32(taken).bool(wants(stream));
        Ok(out)
    }

    /// Opens a closed host decoder again with the stream's configuration, under the next revision.
    fn reopen(&self, stream: &mut HostStream, backend: &dyn MediaDecodeBackend) -> Result<Vec<u8>> {
        let mut session = match backend.create_session(stream.video_handle, stream.wake.clone()) {
            Ok(session) => session,
            Err(error) => return failed(error),
        };
        if let Some((config, config_gen)) = stream.video_config.clone() {
            if let Err(error) = session.configure_video(config, config_gen) { return failed(error); }
        }
        if let Some((config, config_gen)) = stream.audio_config.clone() {
            if let Err(error) = session.configure_audio(config, config_gen) { return failed(error); }
        }
        stream.end();
        stream.session = session;
        stream.revision = stream.revision.wrapping_add(1).max(1);
        reply(STATUS_RESYNC, stream.revision).finish()
    }

    /// Drops the host frames among `frames` that `owner` holds.
    fn release(&self, owner: Owner, frames: &[u64]) {
        let mut tables = self.tables.lock().unwrap();
        for id in frames {
            if !tables.frames.get(id).is_some_and(|f| f.owner == owner) { continue; }
            let Some(frame) = tables.frames.remove(id) else { continue };
            if let Some(entry) = tables.streams.get_mut(&frame.stream) { entry.held = entry.held.saturating_sub(1); }
        }
    }

    /// The pictures decoded since the last poll, as metadata naming host frames, with the
    /// stream's credit, clock and end.
    fn poll(&self, stream: &mut HostStream, owner: Owner, stream_id: u64) -> std::result::Result<WireOut, MediaDecodeError> {
        // The first wake after this poll reaches the site.
        stream.armed.store(true, Ordering::Release);
        let mut decoded = Vec::new();
        stream.session.poll_video_frames(&mut decoded)?;
        stream.waiting.extend(decoded);
        let mut handed = Vec::new();
        {
            let mut tables = self.tables.lock().unwrap();
            let Tables { next_id, streams, frames, .. } = &mut *tables;
            // A stream its site dropped while this poll waited for it is gone.
            let Some(entry) = streams.get_mut(&stream_id) else { return Ok(reply(STATUS_RESYNC, 0)) };
            while entry.held < HELD_FRAMES {
                let Some(frame) = stream.waiting.pop_front() else { break };
                *next_id += 1;
                let id = *next_id;
                handed.push(VideoFrameSurface {
                    frame_id: frame.frame_id, pts_ns: frame.pts_ns, duration_ns: frame.duration_ns, width: frame.width,
                    height: frame.height, orientation: frame.orientation, layout: frame.layout, color: frame.color,
                    backing: VideoFrameBacking::HostRef(id), lease: None,
                });
                frames.insert(id, HostFrame { owner, stream: stream_id, frame });
                entry.held += 1;
            }
        }
        let session = stream.session.as_ref();
        // Pictures still waiting here have not reached the site's end of the stream.
        let eos = session.video_eos_reached() && stream.waiting.is_empty();
        let flags = u8::from(stream.wants_video()) | u8::from(session.wants_audio_input()) << 1 | u8::from(eos) << 2;
        let mut out = reply(STATUS_OK, stream.revision);
        out.u8(flags);
        put_clock(&mut out, session.audio_clock());
        out.u32(handed.len() as u32);
        for frame in handed {
            let bytes = codec::encode_video_frame(&VideoFramePacket { frame, lease_token: None })
                .map_err(|e| MediaDecodeError::DecodeFailed(e.to_string()))?;
            out.bytes(&bytes);
        }
        Ok(out)
    }

    /// What a site let go of (`MEDIA_DROP`): its pictures are released and its streams end.
    /// Ids of another owner, and ids already gone, are passed over.
    pub(super) fn dropped(&self, authority: &Authority, wire: u64, bytes: &[u8]) -> Result<()> {
        let owner = (authority.peer.process_incarnation, wire);
        let (mut frames, mut streams) = (Vec::new(), Vec::new());
        let mut input = WireIn::new(bytes);
        while input.end().is_err() {
            match input.u8()? {
                0 => frames.push(input.u64()?),
                1 => streams.push(input.u64()?),
                _ => return Err(invalid()),
            }
        }
        self.release(owner, &frames);
        if streams.is_empty() { return Ok(()); }
        let gone: Vec<_> = {
            let mut tables = self.tables.lock().unwrap();
            streams.retain(|id| tables.streams.get(id).is_some_and(|entry| entry.owner == owner));
            tables.frames.retain(|_, frame| !streams.contains(&frame.stream));
            streams.iter().filter_map(|id| tables.streams.remove(id)).collect()
        };
        for entry in gone { entry.stream.lock().unwrap().end(); }
        Ok(())
    }

    /// Ends every stream of a dead process and drops its host frames.
    pub(super) fn retire_process(&self, process: ProcessIncarnation) {
        retire(&self.tables, |owner| owner.0 == process);
    }

    /// Registers the wire's lifetime in its link's cancel registry, once, and again if the
    /// registry lost it. A link that already stopped refuses the request and keeps nothing.
    fn watch_wire(&self, authority: &Authority, owner: Owner) -> Result<()> {
        let existing = self.tables.lock().unwrap().wires.get(&owner).map(|life| life.token.clone());
        let token = existing.unwrap_or_else(|| {
            let token = net::CancelToken::new();
            let tables = Arc::downgrade(&self.tables);
            let listener = token.on_cancel(move || {
                if let Some(tables) = tables.upgrade() { retire(&tables, |o| *o == owner); }
            });
            let mut tables = self.tables.lock().unwrap();
            tables.wires.entry(owner).or_insert(WireLife { token, _listener: listener }).token.clone()
        });
        let key = (owner.1, MEDIA_LIFETIME);
        authority.cancels.lock().unwrap().entry(key).or_insert_with(|| token.clone());
        // The link's stop closes this account before it takes the registry: seen open here, the
        // registration above is cancelled with the link.
        if authority.reserved.lock().unwrap().is_none() {
            authority.cancels.lock().unwrap().remove(&key);
            token.cancel();
            return Err(SiteError::Disconnected);
        }
        Ok(())
    }

    pub(super) fn resolve(&self, authority: &Authority, wire: u64, frame: &mut VideoFrameSurface) -> Result<()> {
        // A renderer-supplied reference must never reach the compositor unresolved.
        let VideoFrameBacking::HostRef(id) = frame.backing else { return Ok(()) };
        let owner = (authority.peer.process_incarnation, wire);
        let tables = self.tables.lock().unwrap();
        let held = tables.frames.get(&id).filter(|held| held.owner == owner).ok_or_else(invalid)?;
        *frame = held.frame.clone();
        Ok(())
    }
}

/// What a site let go of without a request of its own.
pub(super) enum Dropped {
    Frame(u64),
    Stream(u64),
}

/// The renderer's end of the media protocol, shared by every wire of a site process: the queue
/// of what its pages dropped, which the renderer loop sends, and the page wakes of its streams.
#[derive(Clone)]
pub(super) struct SiteMedia {
    dropped: mpsc::Sender<(u64, Dropped)>,
    runner: thread::Thread,
    wakes: Arc<Mutex<HashMap<(u64, u64), WakeFn>>>,
}

impl SiteMedia {
    /// The media end of a renderer loop on `runner`, and the queue of what its pages drop.
    pub(super) fn new(runner: thread::Thread) -> (Self, mpsc::Receiver<(u64, Dropped)>) {
        let (dropped, queue) = mpsc::channel();
        (Self { dropped, runner, wakes: Arc::default() }, queue)
    }

    /// Queues `what` for the renderer loop. It neither blocks nor calls the host, so any drop
    /// on any thread may.
    fn drop_later(&self, wire: u64, what: Dropped) {
        if self.dropped.send((wire, what)).is_ok() { self.runner.unpark(); }
    }

    /// Hands a host session's wake (`MEDIA_WAKE`) to its page.
    pub(super) fn wake(&self, wire: u64, bytes: &[u8]) -> Result<()> {
        let stream = u64::from_le_bytes(bytes.try_into().map_err(|_| invalid())?);
        let wake = self.wakes.lock().unwrap().get(&(wire, stream)).cloned();
        if let Some(wake) = wake { wake(); }
        Ok(())
    }

    fn watch(&self, wire: u64, stream: u64, wake: Option<WakeFn>) {
        let mut wakes = self.wakes.lock().unwrap();
        match wake {
            Some(wake) => { wakes.insert((wire, stream), wake); }
            None => { wakes.remove(&(wire, stream)); }
        }
    }
}

/// Sends what the site's pages dropped since the last turn, one `MEDIA_DROP` per wire. The
/// renderer loop sends it after the events, so it follows every event that named a picture.
pub(super) fn send_dropped(site: &dyn Port, queue: &mpsc::Receiver<(u64, Dropped)>) -> Result<()> {
    let mut wires = HashMap::<u64, Vec<(u8, u64)>>::new();
    while let Ok((wire, what)) = queue.try_recv() {
        wires.entry(wire).or_default().push(match what { Dropped::Frame(id) => (0, id), Dropped::Stream(id) => (1, id) });
    }
    for (wire, drops) in wires {
        // Nine bytes a drop: however many there are, each message stays within the bound.
        for chunk in drops.chunks(MAX_PACKET / 9) {
            let mut out = WireOut::default();
            for &(tag, id) in chunk { out.u8(tag).u64(id); }
            site.send(Packet::new(MEDIA_DROP, wire, out.finish()?))?;
        }
    }
    Ok(())
}

/// A request of a site session, on its wire's service channel.
type Call = Arc<dyn Fn(u8, Vec<u8>) -> Result<Vec<u8>> + Send + Sync>;

/// A wire's way to the host broker.
struct Proxy {
    call: Call,
    wire: u64,
    media: SiteMedia,
}

/// Why a request did not go through: the host wants the stream created or fed again, or the
/// session failed.
enum Fault {
    Resync(u32),
    Error(MediaDecodeError),
}

impl From<SiteError> for Fault {
    /// A request the link fails, or an answer that does not parse, ends the session.
    fn from(_: SiteError) -> Self { Self::Error(MediaDecodeError::Closed) }
}

impl Fault {
    fn error(self) -> MediaDecodeError {
        match self {
            Self::Resync(_) => MediaDecodeError::Closed,
            Self::Error(error) => error,
        }
    }
}

/// A `STATUS_OK` answer: its revision, and what follows from byte 5.
struct Reply {
    revision: u32,
    bytes: Vec<u8>,
}

impl Reply {
    fn input(&self) -> WireIn<'_> { WireIn::new(&self.bytes[5..]) }
}

impl Proxy {
    fn send(&self, kind: u8, mut out: WireOut) -> std::result::Result<Reply, Fault> {
        let bytes = (self.call)(kind, out.finish()?)?;
        let mut input = WireIn::new(&bytes);
        let (status, revision) = (input.u8()?, input.u32()?);
        match status {
            STATUS_OK => Ok(Reply { revision, bytes }),
            STATUS_RESYNC => Err(Fault::Resync(revision)),
            STATUS_FAILED => Err(Fault::Error(MediaDecodeError::DecodeFailed(input.str()?.to_owned()))),
            _ => Err(invalid().into()),
        }
    }

    /// A new host stream, and its voice's clock.
    fn create(&self, video_handle: u64) -> std::result::Result<(StreamRef, Option<AudioClockSnapshot>), MediaDecodeError> {
        let mut out = WireOut::default();
        out.u64(video_handle);
        let reply = self.send(MEDIA_CREATE, out).map_err(Fault::error)?;
        let mut input = reply.input();
        let created = (|| -> Result<_> {
            let (id, clock) = (input.u64()?, get_clock(&mut input)?);
            input.end()?;
            Ok((id, clock))
        })();
        let (id, clock) = created.map_err(|_| MediaDecodeError::Closed)?;
        Ok((StreamRef { id, revision: reply.revision }, clock))
    }
}

/// A compressed packet as a site session queues, sends and replays it.
trait Coded: Sized {
    type Config: Clone;
    /// Its `MEDIA_PUSH_*`, and its `MEDIA_CONFIG` tag.
    const PUSH: u8;
    const TAG: u8;
    /// The host session's input bound: the most one message carries, and what a page queues
    /// before its packets go out without waiting for its turn.
    const WINDOW: usize;
    /// A decoder needs the packets back to the last keyframe (video), or none before (audio).
    const GOP: bool;
    fn put(&self, out: &mut WireOut);
    fn put_config(config: &Self::Config, out: &mut WireOut);
    /// Its bytes in a message.
    fn size(&self) -> usize;
    fn keyframe(&self) -> bool;
    fn end_ns(&self) -> i64;
}

impl Coded for EncodedVideoPacket {
    type Config = VideoCodecConfig;
    const PUSH: u8 = MEDIA_PUSH_VIDEO;
    const TAG: u8 = 0;
    const WINDOW: usize = 8;
    const GOP: bool = true;
    fn put(&self, out: &mut WireOut) { put_video_packet(out, self) }
    fn put_config(config: &VideoCodecConfig, out: &mut WireOut) { put_video_config(out, config) }
    fn size(&self) -> usize { VIDEO_PACKET_BYTES + self.bytes.len() }
    fn keyframe(&self) -> bool { self.is_keyframe }
    fn end_ns(&self) -> i64 { self.pts_ns.saturating_add(self.duration_ns) }
}

impl Coded for EncodedAudioPacket {
    type Config = AudioCodecConfig;
    const PUSH: u8 = MEDIA_PUSH_AUDIO;
    const TAG: u8 = 1;
    const WINDOW: usize = 16;
    const GOP: bool = false;
    fn put(&self, out: &mut WireOut) { put_audio_packet(out, self) }
    fn put_config(config: &AudioCodecConfig, out: &mut WireOut) { put_audio_config(out, config) }
    fn size(&self) -> usize { AUDIO_PACKET_BYTES + self.bytes.len() }
    fn keyframe(&self) -> bool { true }
    fn end_ns(&self) -> i64 { self.pts_ns.saturating_add(self.duration_ns) }
}

enum Input<P: Coded> {
    Config(P::Config, u32),
    Packet(P),
}

/// One elementary stream of a site session.
struct Track<P: Coded> {
    /// Configurations and packets in the page's order that the host has not taken.
    queue: VecDeque<Input<P>>,
    packets: usize,
    /// The configuration the host decoder has, given again to a stream created anew.
    config: Option<(P::Config, u32)>,
    /// Packets the host took that a new decoder needs again: video back to its keyframe, audio
    /// its voice has not played.
    replay: VecDeque<P>,
    replay_bytes: usize,
    budget: usize,
    /// Video past its budget drops the replay; a resync then skips to the next keyframe.
    whole: bool,
    skip: bool,
    /// The page ended the input; `ended` once the host has it.
    end: bool,
    ended: bool,
    /// The host's credit as of its last answer.
    wants: bool,
}

impl<P: Coded> Track<P> {
    fn new(budget: usize) -> Self {
        Self {
            queue: VecDeque::new(), packets: 0, config: None, replay: VecDeque::new(), replay_bytes: 0, budget, whole: true,
            skip: false, end: false, ended: false, wants: true,
        }
    }

    /// The host's last credit, until the page has queued a whole message.
    fn wants(&self) -> bool { self.wants && self.packets < P::WINDOW }

    fn push(&mut self, packet: P) {
        self.queue.push_back(Input::Packet(packet));
        self.packets += 1;
    }

    fn end_due(&self) -> bool { self.end && self.queue.is_empty() }

    fn forget(&mut self) {
        self.replay.clear();
        self.replay_bytes = 0;
    }

    /// A seek: queued packets and the replay are stale; configurations stay, as a seek keeps them.
    fn flush(&mut self) {
        self.queue.retain(|input| matches!(input, Input::Config(..)));
        self.packets = 0;
        self.forget();
        (self.whole, self.skip, self.end, self.ended, self.wants) = (true, false, false, false, true);
    }

    /// Keeps a packet the host took, for a decoder that has to start again.
    fn took(&mut self, packet: P) {
        if P::GOP && packet.keyframe() {
            self.forget();
            self.whole = true;
        }
        if !self.whole { return; }
        self.replay_bytes += packet.size();
        self.replay.push_back(packet);
        while self.replay_bytes > self.budget {
            if P::GOP {
                self.forget();
                self.whole = false;
                return;
            }
            let Some(old) = self.replay.pop_front() else { break };
            self.replay_bytes -= old.size();
        }
    }

    /// Audio the voice played is not needed again.
    fn played(&mut self, played_pts_ns: i64) {
        while self.replay.front().is_some_and(|packet| packet.end_ns() <= played_pts_ns) {
            if let Some(old) = self.replay.pop_front() { self.replay_bytes -= old.size(); }
        }
    }

    /// Gives a new decoder what the old one had, in front of what is queued: the configuration
    /// (to a stream created anew), then the packets it took, then the end it had.
    fn restart(&mut self, created: bool) {
        self.packets += self.replay.len();
        self.replay_bytes = 0;
        while let Some(packet) = self.replay.pop_back() { self.queue.push_front(Input::Packet(packet)); }
        if let Some((config, config_gen)) = self.config.clone().filter(|_| created) {
            self.queue.push_front(Input::Config(config, config_gen));
        }
        self.skip |= P::GOP && !self.whole;
        self.whole = true;
        (self.end, self.ended, self.wants) = (self.end || self.ended, false, true);
    }

    /// Sends what is queued, in order: each configuration, and packets in messages of the
    /// host's input bound while the host takes them whole.
    fn feed(&mut self, proxy: &Proxy, stream: &SiteStream) -> std::result::Result<(), Fault> {
        loop {
            let mut out = WireOut::default();
            put_ref(&mut out, stream.at());
            match self.queue.front() {
                None => return Ok(()),
                Some(Input::Config(config, config_gen)) => {
                    out.u32(*config_gen).u8(P::TAG);
                    P::put_config(config, &mut out);
                    proxy.send(MEDIA_CONFIG, out)?;
                    let Some(Input::Config(config, config_gen)) = self.queue.pop_front() else { unreachable!() };
                    self.config = Some((config, config_gen));
                }
                // A replay that could not reach back to a keyframe starts at the next one.
                Some(Input::Packet(packet)) if self.skip && !packet.keyframe() => {
                    self.queue.pop_front();
                    self.packets -= 1;
                }
                Some(Input::Packet(_)) => {
                    self.skip = false;
                    if !self.wants { return Ok(()); }
                    let batch = self.batch()?;
                    out.u32(batch as u32);
                    for input in self.queue.iter().take(batch) {
                        if let Input::Packet(packet) = input { packet.put(&mut out); }
                    }
                    let reply = proxy.send(P::PUSH, out)?;
                    let mut input = reply.input();
                    let (taken, wants) = (input.u32()? as usize, input.bool()?);
                    input.end()?;
                    if taken > batch { return Err(invalid().into()); }
                    for _ in 0..taken {
                        let Some(Input::Packet(packet)) = self.queue.pop_front() else { unreachable!() };
                        self.packets -= 1;
                        self.took(packet);
                    }
                    self.wants = wants;
                    if taken < batch { return Ok(()); }
                }
            }
        }
    }

    /// How many packets at the front go in one message: up to the next configuration, the
    /// host's input bound and the message bound.
    fn batch(&self) -> std::result::Result<usize, Fault> {
        let (mut bytes, mut n) = (8 + 4 + 4, 0);
        for input in self.queue.iter().take(P::WINDOW) {
            let Input::Packet(packet) = input else { break };
            bytes += packet.size();
            if bytes > MAX_PACKET { break; }
            n += 1;
        }
        if n == 0 { return Err(Fault::Error(MediaDecodeError::DecodeFailed("a packet past the message bound".into()))); }
        Ok(n)
    }
}

/// The host stream a session and its pictures name. A reopened decoder keeps it, at a new revision.
struct SiteStream {
    id: u64,
    revision: AtomicU32,
}

impl SiteStream {
    fn at(&self) -> StreamRef { StreamRef { id: self.id, revision: self.revision.load(Ordering::Acquire) } }
}

/// Playing, volume, muted and rate.
type Playback = (bool, f32, bool, f64);

/// A page's decoder session in a site process. What the page feeds queues here and goes to the
/// host stream on the page's turn (`poll_video_frames`), or at once when a whole message of
/// packets is queued. Pictures come back as host frames.
struct SiteSession {
    proxy: Arc<Proxy>,
    video_handle: u64,
    wake: WakeFn,
    stream: Arc<SiteStream>,
    video: Track<EncodedVideoPacket>,
    audio: Track<EncodedAudioPacket>,
    /// The page's last seek, and the seek the host has yet to get.
    seek: Option<(u64, i64)>,
    flush: Option<(u64, i64)>,
    /// The voice generation the page started from, for a stream it never sought.
    base_generation: u64,
    playback: Option<Playback>,
    playback_due: bool,
    clock: Option<AudioClockSnapshot>,
    eos: bool,
    /// The latest picture handed to the page since its last seek: a replay decodes it again.
    delivered: Option<i64>,
    /// A resync happened and the stream has decoded nothing since.
    recovering: bool,
    /// A failure of a call that answers nothing (`set_playback_state`), for the page's next poll.
    failed: Option<MediaDecodeError>,
    closed: bool,
}

impl SiteSession {
    fn at(&self) -> StreamRef { self.stream.at() }

    /// Runs `step` with the host. A resync gives the stream back what its old decoder had and
    /// runs `step` again; a decoder lost again before it decoded anything ends the session.
    fn drive(&mut self, mut step: impl FnMut(&mut Self) -> std::result::Result<(), Fault>)
        -> std::result::Result<(), MediaDecodeError>
    {
        if self.closed { return Err(MediaDecodeError::Closed); }
        loop {
            match step(self) {
                Ok(()) => return Ok(()),
                Err(Fault::Resync(_)) if self.recovering => return Err(MediaDecodeError::Closed),
                Err(Fault::Resync(revision)) => self.resync(revision)?,
                Err(Fault::Error(error)) => return Err(error),
            }
        }
    }

    /// The host lost the stream's decoder. A stream it forgot (revision 0) is created anew and
    /// configured again; a reopened one is at `revision`, configured. Either gets again what
    /// the old decoder had, from its keyframe, the page's seek and its playback state. Every
    /// error a page sees ends its media element, so the page never learns of it.
    fn resync(&mut self, revision: u32) -> std::result::Result<(), MediaDecodeError> {
        let created = revision == 0;
        if created {
            let (stream, _) = self.proxy.create(self.video_handle)?;
            self.proxy.media.watch(self.proxy.wire, self.stream.id, None);
            self.proxy.media.watch(self.proxy.wire, stream.id, Some(self.wake.clone()));
            self.stream = Arc::new(SiteStream { id: stream.id, revision: AtomicU32::new(stream.revision) });
        } else {
            self.stream.revision.store(revision, Ordering::Release);
        }
        self.video.restart(created);
        self.audio.restart(created);
        self.flush = Some(self.seek.unwrap_or((self.base_generation, i64::MIN)));
        self.playback_due = self.playback.is_some();
        (self.eos, self.recovering) = (false, true);
        Ok(())
    }

    /// The seek, playback state and ends that are due, in one control message.
    fn control(&mut self) -> std::result::Result<(), Fault> {
        let mut ops = Vec::new();
        if let Some((generation, target_pts_ns)) = self.flush { ops.push(ControlOp::Flush { generation, target_pts_ns }); }
        if let Some((playing, volume, muted, rate)) = self.playback.filter(|_| self.playback_due) {
            ops.push(ControlOp::Playback { playing, volume, muted, rate });
        }
        let ends = (self.video.end_due(), self.audio.end_due());
        if ends.0 { ops.push(ControlOp::EndVideo); }
        if ends.1 { ops.push(ControlOp::EndAudio); }
        if ops.is_empty() { return Ok(()); }
        let mut out = WireOut::default();
        put_ref(&mut out, self.at());
        out.u32(ops.len() as u32);
        for op in &ops { put_op(&mut out, op); }
        self.proxy.send(MEDIA_CONTROL, out)?;
        (self.flush, self.playback_due) = (None, false);
        if ends.0 { (self.video.end, self.video.ended) = (false, true); }
        if ends.1 { (self.audio.end, self.audio.ended) = (false, true); }
        Ok(())
    }

    /// Everything queued, in order: seek and playback, configurations and packets, then the
    /// ends they reach.
    fn deliver(&mut self) -> std::result::Result<(), Fault> {
        self.control()?;
        self.video.feed(&self.proxy, &self.stream)?;
        self.audio.feed(&self.proxy, &self.stream)?;
        self.control()
    }

    /// The host's answer for the turn: credit, clock, end, and the new pictures as host frames.
    fn poll(&mut self, out: &mut Vec<VideoFrameSurface>) -> std::result::Result<(), Fault> {
        let mut request = WireOut::default();
        put_ref(&mut request, self.at());
        let reply = self.proxy.send(MEDIA_POLL, request)?;
        let mut input = reply.input();
        let flags = input.u8()?;
        let clock = get_clock(&mut input)?;
        let n = input.count(1)?;
        let mut pictures = Vec::with_capacity(n);
        for _ in 0..n { pictures.push(codec::decode_video_frame(input.bytes()?)?.frame); }
        input.end()?;
        (self.video.wants, self.audio.wants, self.eos) = (flags & 1 != 0, flags & 2 != 0, flags & 4 != 0);
        let played = clock.map(|c| c.played_pts_ns);
        if !pictures.is_empty() || played.is_some_and(|pts| self.clock.is_none_or(|then| then.played_pts_ns != pts)) {
            self.recovering = false;
        }
        // Audio of this seek that played needs no replay; with no voice, none does.
        match clock {
            Some(c) if self.seek.is_none_or(|(generation, _)| generation == c.generation) => self.audio.played(c.played_pts_ns),
            Some(_) => {}
            None => self.audio.forget(),
        }
        self.clock = clock;
        for mut frame in pictures {
            let VideoFrameBacking::HostRef(id) = frame.backing else { return Err(invalid().into()) };
            frame.lease = Some(FrameLease::new(Arc::new(HostPicture { frame: id, stream: self.stream.clone(), proxy: self.proxy.clone() })));
            // A replay decodes again what the page already has.
            if self.delivered.is_some_and(|pts| frame.pts_ns <= pts) { continue; }
            self.delivered = Some(frame.pts_ns);
            out.push(frame);
        }
        Ok(())
    }
}

impl MediaDecoderSession for SiteSession {
    fn configure_video(&mut self, config: VideoCodecConfig, config_gen: u32) -> std::result::Result<(), MediaDecodeError> {
        if self.closed { return Err(MediaDecodeError::Closed); }
        self.video.queue.push_back(Input::Config(config, config_gen));
        Ok(())
    }

    fn configure_audio(&mut self, config: AudioCodecConfig, config_gen: u32) -> std::result::Result<(), MediaDecodeError> {
        if self.closed { return Err(MediaDecodeError::Closed); }
        self.audio.queue.push_back(Input::Config(config, config_gen));
        Ok(())
    }

    fn wants_video_input(&self) -> bool { !self.closed && self.video.wants() }
    fn wants_audio_input(&self) -> bool { !self.closed && self.audio.wants() }

    fn push_video(&mut self, pkt: EncodedVideoPacket) -> std::result::Result<(), MediaDecodeError> {
        if self.closed { return Err(MediaDecodeError::Closed); }
        self.video.push(pkt);
        // A whole message goes at once, so a decoder that takes more (seek preroll) fills in one turn.
        if self.video.packets >= EncodedVideoPacket::WINDOW { self.drive(Self::deliver)?; }
        Ok(())
    }

    fn push_audio(&mut self, pkt: EncodedAudioPacket) -> std::result::Result<(), MediaDecodeError> {
        if self.closed { return Err(MediaDecodeError::Closed); }
        self.audio.push(pkt);
        if self.audio.packets >= EncodedAudioPacket::WINDOW { self.drive(Self::deliver)?; }
        Ok(())
    }

    fn end_video_input(&mut self) { self.video.end = true; }
    fn end_audio_input(&mut self) { self.audio.end = true; }

    fn flush(&mut self, generation: u64, target_pts_ns: i64) {
        self.seek = Some((generation, target_pts_ns));
        self.flush = self.seek;
        self.video.flush();
        self.audio.flush();
        (self.eos, self.delivered) = (false, None);
    }

    fn set_playback_state(&mut self, playing: bool, volume: f32, muted: bool, rate: f64) {
        (self.playback, self.playback_due) = (Some((playing, volume, muted, rate)), true);
        // A paused player stops polling, so the state goes now. A failure waits for the next poll.
        if let Err(error) = self.drive(Self::control) { self.failed.get_or_insert(error); }
    }

    fn poll_video_frames(&mut self, out: &mut Vec<VideoFrameSurface>) -> std::result::Result<(), MediaDecodeError> {
        if self.closed { return Ok(()); }
        if let Some(error) = self.failed.take() { return Err(error); }
        self.drive(|session| {
            session.deliver()?;
            session.poll(out)
        })
    }

    fn take_error(&mut self) -> Option<MediaDecodeError> { self.failed.take() }

    fn audio_clock(&self) -> Option<AudioClockSnapshot> { self.clock }
    fn video_eos_reached(&self) -> bool { self.eos }

    fn close(&mut self) {
        if std::mem::replace(&mut self.closed, true) { return; }
        self.proxy.media.watch(self.proxy.wire, self.stream.id, None);
        let mut out = WireOut::default();
        put_ref(&mut out, self.at());
        let _ = self.proxy.send(MEDIA_CLOSE, out);
    }
}

impl Drop for SiteSession {
    /// A session dropped unclosed ends on the host through the renderer loop, never from here.
    fn drop(&mut self) {
        if self.closed { return; }
        self.proxy.media.watch(self.proxy.wire, self.stream.id, None);
        self.proxy.media.drop_later(self.proxy.wire, Dropped::Stream(self.stream.id));
    }
}

/// A picture held on the host, as a site page holds it.
struct HostPicture {
    frame: u64,
    stream: Arc<SiteStream>,
    proxy: Arc<Proxy>,
}

impl FrameRelease for HostPicture {
    /// The accounted host readback (`MEDIA_READ_RGBA`), for `drawImage(video)` and captures.
    fn read_rgba8(&self) -> Option<(u32, u32, Vec<u8>)> {
        let mut out = WireOut::default();
        put_ref(&mut out, self.stream.at());
        out.u64(self.frame);
        let reply = self.proxy.send(MEDIA_READ_RGBA, out).ok()?;
        let mut input = reply.input();
        let (width, height, rgba) = (input.u32().ok()?, input.u32().ok()?, input.bytes().ok()?);
        input.end().ok()?;
        (rgba.len() as u64 == u64::from(width) * u64::from(height) * 4).then(|| (width, height, rgba.to_vec()))
    }
}

impl Drop for HostPicture {
    /// The page's last clone gone, the host frame is released through the renderer loop.
    fn drop(&mut self) { self.proxy.media.drop_later(self.proxy.wire, Dropped::Frame(self.frame)); }
}

/// A site process's media backend: decoder sessions on the host, fed over the wire.
struct SiteBackend {
    proxy: Arc<Proxy>,
    capabilities: MediaCodecSupport,
    /// What a video and an audio replay may hold: the page's own buffer bounds.
    budgets: (usize, usize),
}

impl MediaDecodeBackend for SiteBackend {
    fn capabilities(&self) -> MediaCodecSupport { self.capabilities.clone() }

    fn create_session(&self, video_handle: VideoHandle, wake: WakeFn) -> std::result::Result<Box<dyn MediaDecoderSession>, MediaDecodeError> {
        let (stream, clock) = self.proxy.create(video_handle.0)?;
        self.proxy.media.watch(self.proxy.wire, stream.id, Some(wake.clone()));
        Ok(Box::new(SiteSession {
            proxy: self.proxy.clone(), video_handle: video_handle.0, wake,
            stream: Arc::new(SiteStream { id: stream.id, revision: AtomicU32::new(stream.revision) }),
            video: Track::new(self.budgets.0), audio: Track::new(self.budgets.1), seek: None, flush: None,
            base_generation: clock.map_or(0, |c| c.generation), playback: None, playback_due: false, clock, eos: false,
            delivered: None, recovering: false, failed: None, closed: false,
        }))
    }
}

/// Gives a site process's pages decoder sessions on the host when the host decodes: its
/// capabilities arrive in the init snapshot.
pub(super) fn install(client: &Client, config: &mut crate::RuntimeConfig) {
    if config.media_capabilities == MediaCodecSupport::default() { return; }
    let (wire, media, client) = (client.wire, client.media.clone(), client.clone());
    let call: Call = Arc::new(move |kind, bytes| client.call(kind, bytes));
    config.media_backend = Some(Arc::new(SiteBackend {
        proxy: Arc::new(Proxy { call, wire, media }),
        capabilities: config.media_capabilities.clone(),
        budgets: (config.max_video_buffer_bytes, config.max_audio_buffer_bytes),
    }));
}

/// The lifecycle of a WebAudio ring, stored in its header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u64)]
pub enum AudioRingState {
    /// Mapped by both sides; the reader plays silence.
    Mapped = 0,
    /// The writer streams samples; a short read is an underrun.
    Live = 1,
    /// The writer has written its last samples; the reader plays them out.
    Draining = 2,
    /// The host took the ring back; the reader acknowledges and plays silence.
    Retired = 3,
}

impl AudioRingState {
    fn from_word(word: u64) -> Self {
        match word {
            0 => Self::Mapped,
            1 => Self::Live,
            2 => Self::Draining,
            _ => Self::Retired,
        }
    }
}

/// The layout of one WebAudio ring mapping, shared by a site process (the writer) and the host's
/// realtime mixer (the reader): [`AudioRingLayout::HEADER_WORDS`] little-endian 64-bit words, then
/// `capacity_frames * channels` interleaved 32-bit float samples.
///
/// | word | owner | meaning |
/// |---:|---|---|
/// | 0 | host | magic `MPWAUD01` |
/// | 1 | host | `capacity_frames << 32 \| channels` |
/// | 2 | writer | frames written, monotonic |
/// | 3 | reader | frames read, monotonic |
/// | 4 | writer, host | [`AudioRingState`] |
/// | 5 | host | retirement generation |
/// | 6 | reader | last retirement generation acknowledged |
/// | 7 | reader | underruns |
///
/// Each word has one writer at a time, so neither side locks; positions publish with release and
/// read with acquire. The host maps the ring, hands the writer end to the site and the reader end
/// to the mixer, and unmaps only after the reader acknowledged a retirement, on its own thread,
/// so the realtime thread never frees it. A site process that dies leaves a ring the host retires.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioRingLayout {
    pub capacity_frames: u32,
    pub channels: u32,
}

impl AudioRingLayout {
    pub const HEADER_WORDS: usize = 8;
    pub const MAGIC: u64 = u64::from_le_bytes(*b"MPWAUD01");

    pub fn bytes(&self) -> usize {
        Self::HEADER_WORDS * 8 + self.samples() * 4
    }

    fn samples(&self) -> usize {
        self.capacity_frames as usize * self.channels as usize
    }
}

const WRITTEN: usize = 2;
const READ: usize = 3;
const STATE: usize = 4;
const GENERATION: usize = 5;
const ACKED: usize = 6;
const UNDERRUNS: usize = 7;

struct RingMapping {
    layout: AudioRingLayout,
    header: [AtomicU64; AudioRingLayout::HEADER_WORDS],
    samples: Box<[AtomicU32]>,
}

/// The host's handle on one ring mapping.
pub struct AudioRing {
    mapping: Arc<RingMapping>,
}

/// The site's end: writes samples, never waits.
pub struct AudioRingWriter {
    mapping: Arc<RingMapping>,
}

/// The realtime mixer's end: reads samples without allocating, locking or freeing.
pub struct AudioRingReader {
    mapping: Arc<RingMapping>,
}

impl AudioRing {
    pub fn map(layout: AudioRingLayout) -> (Self, AudioRingWriter, AudioRingReader) {
        let header = std::array::from_fn(|word| AtomicU64::new(match word {
            0 => AudioRingLayout::MAGIC,
            1 => u64::from(layout.capacity_frames) << 32 | u64::from(layout.channels),
            _ => 0,
        }));
        let samples = (0..layout.samples()).map(|_| AtomicU32::new(0)).collect();
        let mapping = Arc::new(RingMapping { layout, header, samples });
        (Self { mapping: mapping.clone() }, AudioRingWriter { mapping: mapping.clone() }, AudioRingReader { mapping })
    }

    pub fn layout(&self) -> AudioRingLayout {
        self.mapping.layout
    }

    pub fn state(&self) -> AudioRingState {
        AudioRingState::from_word(self.mapping.header[STATE].load(Ordering::Acquire))
    }

    pub fn underruns(&self) -> u64 {
        self.mapping.header[UNDERRUNS].load(Ordering::Relaxed)
    }

    /// Takes the ring back: the writer's samples stop playing at the reader's next callback.
    pub fn retire(&self) {
        let header = &self.mapping.header;
        header[GENERATION].fetch_add(1, Ordering::AcqRel);
        header[STATE].store(AudioRingState::Retired as u64, Ordering::Release);
    }

    /// Whether the reader acknowledged the latest retirement, after which the host may unmap.
    pub fn reader_released(&self) -> bool {
        let header = &self.mapping.header;
        self.state() == AudioRingState::Retired
            && header[ACKED].load(Ordering::Acquire) == header[GENERATION].load(Ordering::Acquire)
    }
}

impl AudioRingWriter {
    /// Starts playback of what is written.
    pub fn start(&self) {
        let _ = self.mapping.header[STATE].compare_exchange(
            AudioRingState::Mapped as u64, AudioRingState::Live as u64, Ordering::AcqRel, Ordering::Acquire);
    }

    /// Writes whole interleaved frames while there is room; returns the frames written.
    pub fn write(&self, interleaved: &[f32]) -> usize {
        let RingMapping { layout, header, samples } = &*self.mapping;
        if AudioRingState::from_word(header[STATE].load(Ordering::Acquire)) == AudioRingState::Retired { return 0; }
        let (capacity, channels) = (u64::from(layout.capacity_frames), layout.channels as usize);
        let written = header[WRITTEN].load(Ordering::Relaxed);
        let free = capacity - (written - header[READ].load(Ordering::Acquire));
        let frames = (interleaved.len() / channels.max(1)).min(free as usize);
        for (i, frame) in interleaved.chunks_exact(channels).take(frames).enumerate() {
            let base = ((written + i as u64) % capacity) as usize * channels;
            for (c, sample) in frame.iter().enumerate() { samples[base + c].store(sample.to_bits(), Ordering::Relaxed); }
        }
        header[WRITTEN].store(written + frames as u64, Ordering::Release);
        frames
    }

    /// No more samples follow; what was written plays out.
    pub fn finish(&self) {
        let _ = self.mapping.header[STATE].compare_exchange(
            AudioRingState::Live as u64, AudioRingState::Draining as u64, Ordering::AcqRel, Ordering::Acquire);
    }
}

impl AudioRingReader {
    /// Fills `out` (interleaved) from the ring, with silence where it has nothing; returns the
    /// frames that came from the ring. Never allocates, locks or blocks.
    pub fn read(&self, out: &mut [f32]) -> usize {
        let RingMapping { layout, header, samples } = &*self.mapping;
        let state = AudioRingState::from_word(header[STATE].load(Ordering::Acquire));
        if state == AudioRingState::Retired {
            header[ACKED].store(header[GENERATION].load(Ordering::Acquire), Ordering::Release);
        }
        if matches!(state, AudioRingState::Mapped | AudioRingState::Retired) {
            out.fill(0.0);
            return 0;
        }
        let (capacity, channels) = (u64::from(layout.capacity_frames), layout.channels as usize);
        let read = header[READ].load(Ordering::Relaxed);
        let ready = header[WRITTEN].load(Ordering::Acquire) - read;
        let wanted = out.len() / channels.max(1);
        let frames = wanted.min(ready as usize);
        for (i, frame) in out.chunks_exact_mut(channels).enumerate() {
            if i < frames {
                let base = ((read + i as u64) % capacity) as usize * channels;
                for (c, sample) in frame.iter_mut().enumerate() { *sample = f32::from_bits(samples[base + c].load(Ordering::Relaxed)); }
            } else {
                frame.fill(0.0);
            }
        }
        header[READ].store(read + frames as u64, Ordering::Release);
        if frames < wanted && state == AudioRingState::Live {
            header[UNDERRUNS].fetch_add(1, Ordering::Relaxed);
        }
        frames
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use super::super::{site_peer, HostTransportServices};
    use crate::{BrowserContextId, CapabilityBroker};
    use makepad_web_types::media::{VideoColorSpace, VideoPixelLayout};

    fn encode(cmd: &MediaHostCmd) -> (u8, Vec<u8>) {
        let mut out = WireOut::default();
        let kind = match cmd {
            MediaHostCmd::Create { video_handle } => { out.u64(*video_handle); MEDIA_CREATE }
            MediaHostCmd::ConfigVideo { stream, config_gen, config } => {
                put_ref(&mut out, *stream); out.u32(*config_gen).u8(0); put_video_config(&mut out, config); MEDIA_CONFIG
            }
            MediaHostCmd::ConfigAudio { stream, config_gen, config } => {
                put_ref(&mut out, *stream); out.u32(*config_gen).u8(1); put_audio_config(&mut out, config); MEDIA_CONFIG
            }
            MediaHostCmd::PushVideo { stream, packets } => {
                put_ref(&mut out, *stream);
                out.u32(packets.len() as u32);
                for p in packets { put_video_packet(&mut out, p); }
                MEDIA_PUSH_VIDEO
            }
            MediaHostCmd::PushAudio { stream, packets } => {
                put_ref(&mut out, *stream);
                out.u32(packets.len() as u32);
                for p in packets { put_audio_packet(&mut out, p); }
                MEDIA_PUSH_AUDIO
            }
            MediaHostCmd::Control { stream, ops } => {
                put_ref(&mut out, *stream);
                out.u32(ops.len() as u32);
                for op in ops { put_op(&mut out, op); }
                MEDIA_CONTROL
            }
            MediaHostCmd::Poll { stream } => { put_ref(&mut out, *stream); MEDIA_POLL }
            MediaHostCmd::ReadRgba { stream, frame } => { put_ref(&mut out, *stream); out.u64(*frame); MEDIA_READ_RGBA }
            MediaHostCmd::Close { stream } => { put_ref(&mut out, *stream); MEDIA_CLOSE }
        };
        (kind, out.finish().unwrap())
    }

    /// What the fake host decoders saw and hold.
    #[derive(Default)]
    pub(in crate::process_transport) struct Log {
        sessions: u32,
        pushed: Vec<i64>,
        configs: u32,
        pub(in crate::process_transport) closed: u32,
        pub(in crate::process_transport) taps_cleared: u32,
        ready: Vec<VideoFrameSurface>,
        close_next_push: bool,
        /// The host opens no decoder.
        refuse_sessions: bool,
        flushes: Vec<(u64, i64)>,
        playback: Vec<bool>,
        /// The wake each session was created with.
        wakes: Vec<WakeFn>,
    }

    pub(in crate::process_transport) struct Backend(pub(in crate::process_transport) Arc<Mutex<Log>>);
    struct Session(Arc<Mutex<Log>>);

    impl MediaDecodeBackend for Backend {
        fn capabilities(&self) -> MediaCodecSupport { MediaCodecSupport { aac: true, ..Default::default() } }
        fn create_session(&self, _: VideoHandle, wake: WakeFn) -> std::result::Result<Box<dyn MediaDecoderSession>, MediaDecodeError> {
            let mut log = self.0.lock().unwrap();
            if log.refuse_sessions { return Err(MediaDecodeError::DecodeFailed("no decoder".into())); }
            log.sessions += 1;
            log.wakes.push(wake);
            Ok(Box::new(Session(self.0.clone())))
        }
    }

    impl MediaDecoderSession for Session {
        fn configure_video(&mut self, _: VideoCodecConfig, _: u32) -> std::result::Result<(), MediaDecodeError> { self.0.lock().unwrap().configs += 1; Ok(()) }
        fn configure_audio(&mut self, _: AudioCodecConfig, _: u32) -> std::result::Result<(), MediaDecodeError> { self.0.lock().unwrap().configs += 1; Ok(()) }
        fn wants_video_input(&self) -> bool { self.0.lock().unwrap().pushed.len() < 4 }
        fn wants_audio_input(&self) -> bool { true }
        fn push_video(&mut self, pkt: EncodedVideoPacket) -> std::result::Result<(), MediaDecodeError> {
            let mut log = self.0.lock().unwrap();
            if std::mem::take(&mut log.close_next_push) { return Err(MediaDecodeError::Closed); }
            log.pushed.push(pkt.pts_ns);
            Ok(())
        }
        fn push_audio(&mut self, _: EncodedAudioPacket) -> std::result::Result<(), MediaDecodeError> { Ok(()) }
        fn end_video_input(&mut self) {}
        fn end_audio_input(&mut self) {}
        fn flush(&mut self, generation: u64, target: i64) {
            let mut log = self.0.lock().unwrap();
            log.pushed.clear();
            log.flushes.push((generation, target));
        }
        fn set_playback_state(&mut self, playing: bool, _: f32, _: bool, _: f64) { self.0.lock().unwrap().playback.push(playing); }
        fn poll_video_frames(&mut self, out: &mut Vec<VideoFrameSurface>) -> std::result::Result<(), MediaDecodeError> {
            out.append(&mut self.0.lock().unwrap().ready);
            Ok(())
        }
        fn audio_clock(&self) -> Option<AudioClockSnapshot> { None }
        fn video_eos_reached(&self) -> bool { false }
        fn close(&mut self) { self.0.lock().unwrap().closed += 1; }
        fn set_audio_tap(&mut self, tap: Option<Arc<dyn makepad_web_types::media::MediaAudioTap>>) {
            if tap.is_none() { self.0.lock().unwrap().taps_cleared += 1; }
        }
    }

    fn decoded(pts: i64) -> VideoFrameSurface {
        VideoFrameSurface {
            frame_id: pts as u64 + 1, pts_ns: pts, duration_ns: 40, width: 1920, height: 1080, orientation: Default::default(),
            layout: VideoPixelLayout::CpuNv12, color: VideoColorSpace::BT709,
            backing: VideoFrameBacking::CpuBytes(Arc::new(vec![7; 1920 * 1080 * 3 / 2])), lease: None,
        }
    }

    struct Rig {
        log: Arc<Mutex<Log>>,
        host: Arc<HostTransportServices>,
    }

    impl Rig {
        fn new() -> Self {
            let log = Arc::new(Mutex::new(Log::default()));
            let services = crate::HostServiceBundle { media_backend: Some(Arc::new(Backend(log.clone()))), ..Default::default() };
            Self { log, host: Arc::new(HostTransportServices::new(services, None)) }
        }

        fn process(&self) -> Authority {
            super::super::tests::test_authority(site_peer(BrowserContextId(3)), Arc::new(CapabilityBroker::new()),
                Arc::new(net::MockTransport::default()), self.host.clone())
        }

        /// Pictures handed to sites and not released.
        fn held(&self) -> usize { self.host.media.tables.lock().unwrap().streams.values().map(|entry| entry.held).sum() }
    }

    fn send(authority: &Authority, wire: u64, cmd: MediaHostCmd) -> Result<(u8, u32, Vec<u8>)> {
        let (kind, bytes) = encode(&cmd);
        let reply = authority.host.media.request(authority, Packet::new(kind, wire, bytes))?;
        let mut input = WireIn::new(&reply);
        let (status, revision) = (input.u8()?, input.u32()?);
        let rest = input.raw(reply.len() - 5)?.to_vec();
        Ok((status, revision, rest))
    }

    fn create(authority: &Authority, wire: u64) -> StreamRef {
        let (status, revision, rest) = send(authority, wire, MediaHostCmd::Create { video_handle: 5 }).unwrap();
        assert_eq!(status, STATUS_OK);
        let mut input = WireIn::new(&rest);
        let id = input.u64().unwrap();
        assert_eq!(get_clock(&mut input).unwrap(), None, "the fake has no voice");
        input.end().unwrap();
        StreamRef { id, revision }
    }

    fn video_packets(pts: &[i64]) -> Vec<EncodedVideoPacket> {
        pts.iter().map(|&pts_ns| EncodedVideoPacket { pts_ns, dts_ns: pts_ns, duration_ns: 40, is_keyframe: pts_ns == 0, config_gen: 1, bytes: vec![1; 32] }).collect()
    }

    /// The frames of a poll reply: video credit and the metadata each picture crossed as.
    fn poll(authority: &Authority, wire: u64, stream: StreamRef) -> (bool, Vec<(VideoFrameSurface, usize)>) {
        let (status, _, rest) = send(authority, wire, MediaHostCmd::Poll { stream }).unwrap();
        assert_eq!(status, STATUS_OK);
        let mut input = WireIn::new(&rest);
        let flags = input.u8().unwrap();
        assert!(!input.bool().unwrap(), "the fake has no audio clock");
        let n = input.u32().unwrap();
        let frames = (0..n).map(|_| {
            let bytes = input.bytes().unwrap();
            (codec::decode_video_frame(bytes).unwrap().frame, bytes.len())
        }).collect();
        input.end().unwrap();
        (flags & 1 != 0, frames)
    }

    /// Opens a stream on `wire` that hands out one host picture: the stream's id and the picture.
    pub(in crate::process_transport) fn playing(authority: &Authority, log: &Mutex<Log>, wire: u64) -> (u64, VideoFrameSurface) {
        let stream = create(authority, wire);
        log.lock().unwrap().ready.push(decoded(0));
        let (_, mut frames) = poll(authority, wire, stream);
        (stream.id, frames.remove(0).0)
    }

    /// Whether the host still has stream `id` of `wire`.
    pub(in crate::process_transport) fn live(authority: &Authority, wire: u64, id: u64) -> bool {
        send(authority, wire, MediaHostCmd::Poll { stream: StreamRef { id, revision: 1 } }).unwrap().0 == STATUS_OK
    }

    #[test]
    fn pictures_stay_on_the_host_and_resolve_only_for_their_wire() {
        let rig = Rig::new();
        let (site, other) = (rig.process(), rig.process());
        let stream = create(&site, 1);
        assert_ne!(create(&site, 1).id, stream.id, "host-issued ids are never reused");
        let config = VideoCodecConfig {
            codec: VideoCodecKind::Hevc, width: 3840, height: 2160, orientation: VideoOrientation { rotation: VideoRotation::Deg90, mirrored: true },
            bit_depth: 10, color: VideoColorSpace::BT709, extra_data: vec![1, 2, 3], nal_length_size: 4,
        };
        assert_eq!(send(&site, 1, MediaHostCmd::ConfigVideo { stream, config_gen: 1, config }).unwrap().0, STATUS_OK);
        let (status, _, taken) = send(&site, 1, MediaHostCmd::PushVideo { stream, packets: video_packets(&[0, 40, 80, 120, 160, 200]) }).unwrap();
        assert_eq!((status, u32::from_le_bytes(taken[..4].try_into().unwrap())), (STATUS_OK, 4), "the session's input bound refuses the rest");
        assert_eq!(taken[4..], [0], "and the reply withdraws the credit");
        rig.log.lock().unwrap().ready.extend([decoded(0), decoded(40)]);
        let (_, frames) = poll(&site, 1, stream);
        assert_eq!(frames.len(), 2);
        for (frame, bytes) in &frames {
            assert!(matches!(frame.backing, VideoFrameBacking::HostRef(_)) && *bytes <= 64, "{bytes} bytes cross, no pixels");
        }
        let mut put = frames[0].0.clone();
        let mut foreign = put.clone();
        assert!(other.host.media.resolve(&other, 1, &mut foreign).is_err(), "another process cannot name it");
        assert!(site.host.media.resolve(&site, 2, &mut foreign).is_err(), "nor another wire of the same process");
        site.host.media.resolve(&site, 1, &mut put).unwrap();
        assert!(matches!(&put.backing, VideoFrameBacking::CpuBytes(bytes) if bytes.len() == 1920 * 1080 * 3 / 2));
        assert_eq!(send(&other, 1, MediaHostCmd::Poll { stream }).unwrap().0, STATUS_RESYNC, "foreign streams look unknown");
        let VideoFrameBacking::HostRef(first) = frames[0].0.backing else { unreachable!() };
        send(&site, 1, MediaHostCmd::Control { stream, ops: vec![ControlOp::Release(first)] }).unwrap();
        let mut released = frames[0].0.clone();
        assert!(site.host.media.resolve(&site, 1, &mut released).is_err(), "a released picture is gone");
        assert!(matches!(send(&site, 1, MediaHostCmd::Poll { stream: StreamRef { id: stream.id, revision: 9 } }), Ok((STATUS_RESYNC, 1, _))));
        let (kind, mut bytes) = encode(&MediaHostCmd::Poll { stream });
        bytes.pop();
        assert!(site.host.media.request(&site, Packet::new(kind, 1, bytes)).is_err(), "a truncated command is refused");
    }

    #[test]
    fn a_closed_decoder_reopens_under_the_next_revision() {
        let rig = Rig::new();
        let site = rig.process();
        let stream = create(&site, 1);
        let config = AudioCodecConfig { codec: AudioCodecKind::Opus, sample_rate: 48_000, channels: 2, pre_skip_frames: 312, output_gain_q8: -256, extra_data: vec![] };
        send(&site, 1, MediaHostCmd::ConfigAudio { stream, config_gen: 2, config }).unwrap();
        rig.log.lock().unwrap().close_next_push = true;
        let (status, revision, _) = send(&site, 1, MediaHostCmd::PushVideo { stream, packets: video_packets(&[0]) }).unwrap();
        assert_eq!((status, revision), (STATUS_RESYNC, 2));
        let log = rig.log.lock().unwrap();
        assert_eq!((log.sessions, log.configs, log.closed), (2, 2, 1), "reopened, reconfigured, the old one closed");
        drop(log);
        assert_eq!(send(&site, 1, MediaHostCmd::Poll { stream }).unwrap().0, STATUS_RESYNC, "the old revision resyncs");
        let current = StreamRef { revision: 2, ..stream };
        assert_eq!(send(&site, 1, MediaHostCmd::PushVideo { stream: current, packets: video_packets(&[0]) }).unwrap().0, STATUS_OK);
    }

    #[test]
    fn unreleased_pictures_throttle_the_stream_without_retiring_any() {
        let rig = Rig::new();
        let site = rig.process();
        let stream = create(&site, 1);
        rig.log.lock().unwrap().ready.extend((0..HELD_FRAMES as i64 + 3).map(|i| decoded(i * 40)));
        let (credit, frames) = poll(&site, 1, stream);
        assert_eq!((credit, frames.len()), (false, HELD_FRAMES), "three wait on the host and credit stops");
        let refs: Vec<_> = frames.iter().map(|(f, _)| match f.backing { VideoFrameBacking::HostRef(id) => id, _ => unreachable!() }).collect();
        send(&site, 1, MediaHostCmd::Control { stream, ops: refs[..3].iter().map(|&id| ControlOp::Release(id)).collect() }).unwrap();
        let (credit, more) = poll(&site, 1, stream);
        assert_eq!((credit, more.iter().map(|(f, _)| f.pts_ns).collect::<Vec<_>>()), (true, vec![640, 680, 720]));
        for (frame, _) in &frames[3..] {
            assert!(site.host.media.resolve(&site, 1, &mut frame.clone()).is_ok(), "nothing handed out was retired");
        }
    }

    #[test]
    fn a_closed_tab_or_a_dead_process_ends_its_streams_and_taps() {
        let rig = Rig::new();
        let site = rig.process();
        let (kept, closed) = (create(&site, 1), create(&site, 2));
        rig.log.lock().unwrap().ready.push(decoded(0));
        let (_, frames) = poll(&site, 2, closed);
        // The tab's close cancels every token of its wire, as the link does.
        let token = site.cancels.lock().unwrap().remove(&(2, MEDIA_LIFETIME)).unwrap();
        token.cancel();
        let log = rig.log.lock().unwrap();
        assert_eq!((log.closed, log.taps_cleared), (1, 1));
        drop(log);
        assert!(site.host.media.resolve(&site, 2, &mut frames[0].0.clone()).is_err());
        assert_eq!(send(&site, 2, MediaHostCmd::Poll { stream: closed }).unwrap().0, STATUS_RESYNC);
        assert_eq!(send(&site, 1, MediaHostCmd::Poll { stream: kept }).unwrap().0, STATUS_OK, "the other tab plays on");
        // The link stops: its account closes, then every registered token is cancelled.
        site.reserved.lock().unwrap().take();
        for token in std::mem::take(&mut *site.cancels.lock().unwrap()).into_values() { token.cancel(); }
        assert_eq!(rig.log.lock().unwrap().closed, 2, "the link's stop ends the other tab's stream");
        assert!(matches!(send(&site, 1, MediaHostCmd::Create { video_handle: 1 }), Err(SiteError::Disconnected)));
        assert!(site.cancels.lock().unwrap().is_empty() && site.host.media.tables.lock().unwrap().wires.is_empty(), "a stopped link keeps nothing");
    }

    #[test]
    fn a_site_cannot_name_the_media_lifetime_as_a_network_stream() {
        use super::super::{encode_http, NET_CANCEL, NET_PULL, NET_STREAM};
        let rig = Rig::new();
        let site = rig.process();
        let url = net::Url::parse("https://media.test/").unwrap();
        site.tabs.lock().unwrap().insert(1, url.origin());
        let stream = create(&site, 1);
        let reserved = MEDIA_LIFETIME.to_le_bytes().to_vec();
        let get = encode_http("GET", &url.as_str(), &vec![], &[]).unwrap();
        for (kind, bytes) in [(NET_STREAM, [reserved.clone(), get].concat()), (NET_PULL, reserved.clone()), (NET_CANCEL, reserved)] {
            assert!(site.request(Packet::new(kind, 1, bytes)).is_err(), "stream id u64::MAX is the host's");
        }
        assert_eq!(send(&site, 1, MediaHostCmd::Poll { stream }).unwrap().0, STATUS_OK, "the stream plays on");
        // The registry still holds the media lifetime: cancelling it, as the tab's close does, ends the stream.
        let token = site.cancels.lock().unwrap().remove(&(1, MEDIA_LIFETIME)).expect("the lifetime is registered");
        assert!(!token.is_cancelled());
        token.cancel();
        assert_eq!(rig.log.lock().unwrap().closed, 1);
    }

    /// A site process's end of one wire: its requests go straight to the host broker.
    struct Site {
        authority: Arc<Authority>,
        backend: SiteBackend,
        dropped: mpsc::Receiver<(u64, Dropped)>,
        /// Each request's kind and the bytes of its answer.
        calls: Arc<Mutex<Vec<(u8, usize)>>>,
    }

    #[derive(Default)]
    struct Sent(Mutex<Vec<Packet>>);

    impl Port for Sent {
        fn send(&self, packet: Packet) -> Result<()> { self.0.lock().unwrap().push(packet); Ok(()) }
        fn receive(&self) -> Result<Packet> { Err(SiteError::Disconnected) }
        fn shutdown(&self) {}
    }

    impl Site {
        fn new(rig: &Rig, wire: u64) -> Self {
            let mut authority = rig.process();
            let (media, dropped) = SiteMedia::new(thread::current());
            // The link sends a wake as `MEDIA_WAKE`; the renderer loop hands it to its media end.
            let renderer = media.clone();
            authority.media_wake = Arc::new(move |wire, stream| renderer.wake(wire, &stream.to_le_bytes()).unwrap());
            let (authority, calls) = (Arc::new(authority), Arc::new(Mutex::new(Vec::new())));
            let call: Call = {
                let (authority, calls) = (authority.clone(), calls.clone());
                Arc::new(move |kind, bytes| {
                    let reply = authority.host.media.request(&authority, Packet::new(kind, wire, bytes))?;
                    calls.lock().unwrap().push((kind, reply.len()));
                    Ok(reply)
                })
            };
            let capabilities = rig.host.services.media_backend.as_ref().unwrap().capabilities();
            let backend = SiteBackend { proxy: Arc::new(Proxy { call, wire, media }), capabilities, budgets: (1 << 20, 1 << 20) };
            Self { authority, backend, dropped, calls }
        }

        /// The kinds requested since the last look.
        fn requests(&self) -> Vec<u8> { self.calls.lock().unwrap().drain(..).map(|(kind, _)| kind).collect() }

        /// The renderer loop's drops after its events, as the link hands them to the broker.
        fn send_dropped(&self) {
            let sent = Sent::default();
            send_dropped(&sent, &self.dropped).unwrap();
            for packet in sent.0.into_inner().unwrap() {
                assert_eq!(packet.kind, MEDIA_DROP);
                self.authority.host.media.dropped(&self.authority, packet.id, &packet.bytes).unwrap();
            }
        }
    }

    fn config() -> VideoCodecConfig {
        VideoCodecConfig {
            codec: VideoCodecKind::H264, width: 1920, height: 1080, orientation: Default::default(), bit_depth: 8,
            color: VideoColorSpace::BT709, extra_data: vec![1], nal_length_size: 4,
        }
    }

    fn pts(pictures: &[VideoFrameSurface]) -> Vec<i64> { pictures.iter().map(|picture| picture.pts_ns).collect() }

    #[test]
    fn a_site_session_batches_its_turn_and_its_pictures_stay_on_the_host() {
        let rig = Rig::new();
        let (site, other) = (Site::new(&rig, 1), rig.process());
        let woken = Arc::new(AtomicU32::new(0));
        let page = woken.clone();
        let mut session = site.backend.create_session(VideoHandle(5), Arc::new(move || { page.fetch_add(1, Ordering::Relaxed); })).unwrap();
        assert_eq!(site.requests(), [MEDIA_CREATE]);
        session.configure_video(config(), 1).unwrap();
        session.set_playback_state(true, 1.0, false, 1.0);
        assert_eq!(site.requests(), [MEDIA_CONTROL], "playback goes at once: a paused page stops polling");
        for packet in video_packets(&[0, 40, 80]) {
            assert!(session.wants_video_input());
            session.push_video(packet).unwrap();
        }
        assert!(session.wants_video_input() && site.requests().is_empty(), "credit is cached and packets queue");
        rig.log.lock().unwrap().ready.extend([decoded(0), decoded(40)]);
        let mut pictures = Vec::new();
        session.poll_video_frames(&mut pictures).unwrap();
        let calls = std::mem::take(&mut *site.calls.lock().unwrap());
        assert_eq!(calls.iter().map(|&(kind, _)| kind).collect::<Vec<_>>(), [MEDIA_CONFIG, MEDIA_PUSH_VIDEO, MEDIA_POLL], "one message of each kind");
        let log = rig.log.lock().unwrap();
        assert_eq!((log.configs, &log.pushed[..], &log.playback[..]), (1, &[0, 40, 80][..], &[true][..]));
        drop(log);
        // Status, revision, flags, no clock, a count, then each picture's metadata.
        assert!(calls[2].1 <= 11 + pictures.len() * (4 + 64), "{} bytes answer {} pictures", calls[2].1, pictures.len());
        assert_eq!(pts(&pictures), [0, 40]);
        for picture in &pictures {
            assert!(matches!(picture.backing, VideoFrameBacking::HostRef(_)), "no decoded byte reaches the site");
            assert!(codec::encode_video_frame(&VideoFramePacket { frame: picture.clone(), lease_token: None }).unwrap().len() <= 64);
        }
        let host = &site.authority.host.media;
        assert!(host.resolve(&other, 1, &mut pictures[0].clone()).is_err(), "another process cannot name it");
        assert!(host.resolve(&site.authority, 2, &mut pictures[0].clone()).is_err(), "nor another wire");
        let mut put = pictures[0].clone();
        host.resolve(&site.authority, 1, &mut put).unwrap();
        assert!(matches!(&put.backing, VideoFrameBacking::CpuBytes(bytes) if bytes.len() == 1920 * 1080 * 3 / 2));
        // The page's last clone gone, the renderer loop releases the host frame after its events.
        let named = VideoFrameSurface { lease: None, ..pictures[0].clone() };
        drop(pictures.remove(0));
        assert_eq!(rig.held(), 2, "a drop calls nothing");
        site.send_dropped();
        assert_eq!(rig.held(), 1);
        assert!(host.resolve(&site.authority, 1, &mut named.clone()).is_err(), "the released picture is gone");
        assert!(site.requests().is_empty());

        // A host session's wake reaches the page, once per poll.
        let wake = rig.log.lock().unwrap().wakes[0].clone();
        wake();
        wake();
        assert_eq!(woken.load(Ordering::Relaxed), 1);
        session.poll_video_frames(&mut pictures).unwrap();
        wake();
        assert_eq!(woken.load(Ordering::Relaxed), 2);
        session.poll_video_frames(&mut pictures).unwrap();
        session.close();
        assert_eq!((site.requests().last(), rig.log.lock().unwrap().closed), (Some(&MEDIA_CLOSE), 1));
        wake();
        assert_eq!(woken.load(Ordering::Relaxed), 2, "a closed session's page is not woken");
        // A session dropped unclosed ends on the host through the renderer loop.
        drop(site.backend.create_session(VideoHandle(6), Arc::new(|| {})).unwrap());
        assert_eq!(rig.log.lock().unwrap().closed, 1);
        site.send_dropped();
        assert_eq!(rig.log.lock().unwrap().closed, 2);
    }

    #[test]
    fn a_whole_message_of_packets_goes_before_the_turn_and_what_the_host_refuses_waits() {
        let rig = Rig::new();
        let site = Site::new(&rig, 1);
        let mut session = site.backend.create_session(VideoHandle(5), Arc::new(|| {})).unwrap();
        session.configure_video(config(), 1).unwrap();
        site.requests();
        let mut fed = 0;
        for packet in video_packets(&[0, 40, 80, 120, 160, 200, 240, 280, 320]) {
            if !session.wants_video_input() { break; }
            session.push_video(packet).unwrap();
            fed += 1;
        }
        assert_eq!((fed, site.requests()), (8, vec![MEDIA_CONFIG, MEDIA_PUSH_VIDEO]), "the eighth packet sent the window");
        assert_eq!(rig.log.lock().unwrap().pushed, [0, 40, 80, 120], "the host took what it had room for");
        // The decoder drains; the next turn learns it, the one after sends what waited.
        rig.log.lock().unwrap().pushed.clear();
        let mut pictures = Vec::new();
        session.poll_video_frames(&mut pictures).unwrap();
        assert_eq!(site.requests(), [MEDIA_POLL], "no credit, no push");
        session.poll_video_frames(&mut pictures).unwrap();
        assert_eq!(site.requests(), [MEDIA_PUSH_VIDEO, MEDIA_POLL]);
        assert_eq!(rig.log.lock().unwrap().pushed, [160, 200, 240, 280]);
    }

    #[test]
    fn a_lost_host_decoder_is_fed_again_from_its_keyframe_and_the_page_plays_on() {
        let rig = Rig::new();
        let site = Site::new(&rig, 1);
        let woken = Arc::new(AtomicU32::new(0));
        let page = woken.clone();
        let mut session = site.backend.create_session(VideoHandle(5), Arc::new(move || { page.fetch_add(1, Ordering::Relaxed); })).unwrap();
        session.configure_video(config(), 1).unwrap();
        for packet in video_packets(&[0, 40, 80]) { session.push_video(packet).unwrap(); }
        rig.log.lock().unwrap().ready.push(decoded(0));
        let mut pictures = Vec::new();
        session.poll_video_frames(&mut pictures).unwrap();
        assert_eq!(pts(&pictures), [0]);
        site.requests();

        // The decoder closes at the next push: the host reopens it, configured, under revision 2.
        rig.log.lock().unwrap().close_next_push = true;
        session.push_video(video_packets(&[120]).remove(0)).unwrap();
        rig.log.lock().unwrap().ready.extend([decoded(0), decoded(40)]);
        let mut more = Vec::new();
        session.poll_video_frames(&mut more).unwrap();
        assert_eq!(site.requests(), [MEDIA_PUSH_VIDEO, MEDIA_CONTROL, MEDIA_PUSH_VIDEO, MEDIA_POLL]);
        let log = rig.log.lock().unwrap();
        assert_eq!((log.sessions, log.configs, log.closed), (2, 2, 1), "reopened and configured on the host");
        assert_eq!((&log.pushed[..], &log.flushes[..]), (&[0, 40, 80, 120][..], &[(0, i64::MIN)][..]), "fed again from the keyframe");
        drop(log);
        assert_eq!(pts(&more), [40], "what the page has is not handed again");

        // The host forgets the stream, as a tab's close does: it is created anew and configured.
        site.authority.cancels.lock().unwrap().remove(&(1, MEDIA_LIFETIME)).unwrap().cancel();
        session.poll_video_frames(&mut more).unwrap();
        assert_eq!(site.requests(), [MEDIA_POLL, MEDIA_CREATE, MEDIA_CONTROL, MEDIA_CONFIG, MEDIA_PUSH_VIDEO, MEDIA_POLL]);
        let log = rig.log.lock().unwrap();
        assert_eq!((log.sessions, log.configs, log.closed, &log.pushed[..]), (3, 3, 2, &[0, 40, 80, 120][..]));
        let wake = log.wakes[2].clone();
        drop(log);
        wake();
        assert_eq!(woken.load(Ordering::Relaxed), 1, "the new stream wakes the page");

        // A decoder lost again before it decoded anything ends the session.
        rig.log.lock().unwrap().pushed.clear();
        session.poll_video_frames(&mut more).unwrap();
        rig.log.lock().unwrap().close_next_push = true;
        session.push_video(video_packets(&[160]).remove(0)).unwrap();
        assert_eq!(session.poll_video_frames(&mut more), Err(MediaDecodeError::Closed));
    }

    /// A failure of a call that answers nothing reaches the page: its next poll, or `take_error`.
    #[test]
    fn a_failed_playback_state_reaches_the_page() {
        let rig = Rig::new();
        let site = Site::new(&rig, 1);
        let mut session = site.backend.create_session(VideoHandle(5), Arc::new(|| {})).unwrap();
        session.configure_video(config(), 1).unwrap();
        session.set_playback_state(true, 1.0, false, 1.0);
        assert!(session.take_error().is_none());
        // The host forgets the stream and opens no decoder again.
        site.authority.cancels.lock().unwrap().remove(&(1, MEDIA_LIFETIME)).unwrap().cancel();
        rig.log.lock().unwrap().refuse_sessions = true;
        site.requests();
        for take in [true, false] {
            session.set_playback_state(false, 1.0, false, 1.0);
            assert_eq!(site.requests(), [MEDIA_CONTROL, MEDIA_CREATE], "the stream is created anew, and refused");
            let failed = if take { session.take_error() } else { session.poll_video_frames(&mut Vec::new()).err() };
            assert!(matches!(&failed, Some(MediaDecodeError::DecodeFailed(e)) if e.ends_with("no decoder")), "{failed:?}");
            assert!(session.take_error().is_none() && site.requests().is_empty(), "reported once, from the page's side");
        }
    }

    #[test]
    fn the_webaudio_ring_streams_without_locks_and_retires_on_the_host() {
        let layout = AudioRingLayout { capacity_frames: 4, channels: 2 };
        assert_eq!(layout.bytes(), 64 + 4 * 2 * 4);
        let (ring, writer, reader) = AudioRing::map(layout);
        let mut out = [9.0; 4];
        assert_eq!(reader.read(&mut out), 0, "mapped, not started: silence");
        assert_eq!(out, [0.0; 4]);
        writer.start();
        assert_eq!(writer.write(&[1.0, -1.0, 2.0, -2.0, 3.0, -3.0, 4.0, -4.0, 5.0, -5.0]), 4, "a full ring takes four frames");
        assert_eq!(reader.read(&mut out), 2);
        assert_eq!(out, [1.0, -1.0, 2.0, -2.0]);
        assert_eq!(writer.write(&[5.0, -5.0]), 1);
        let mut long = [0.0; 8];
        assert_eq!(reader.read(&mut long), 3);
        assert_eq!(long, [3.0, -3.0, 4.0, -4.0, 5.0, -5.0, 0.0, 0.0]);
        assert_eq!(ring.underruns(), 1, "a short read while live is an underrun");
        writer.write(&[6.0, -6.0]);
        writer.finish();
        assert_eq!(reader.read(&mut long), 1);
        assert_eq!(ring.underruns(), 1, "draining out is no underrun");
        ring.retire();
        assert!(!ring.reader_released(), "the host waits for the reader before it unmaps");
        assert_eq!(writer.write(&[7.0, -7.0]), 0, "a retired ring takes nothing");
        assert_eq!(reader.read(&mut out), 0);
        assert!(ring.reader_released());
        let stop = Arc::new(AtomicBool::new(false));
        let (ring, writer, reader) = AudioRing::map(AudioRingLayout { capacity_frames: 256, channels: 2 });
        writer.start();
        let rt = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let (mut block, mut next, mut frames) = ([0.0f32; 64], 0.0f32, 0usize);
                while !stop.load(Ordering::Acquire) || frames < 10_000 {
                    let n = reader.read(&mut block);
                    for frame in block[..n * 2].chunks_exact(2) {
                        assert_eq!((frame[0], frame[1]), (next, -next), "samples arrive whole and in order");
                        next += 1.0;
                    }
                    frames += n;
                    if n == 0 { std::thread::yield_now(); }
                }
                frames
            })
        };
        let mut sent = 0usize;
        while sent < 10_000 {
            let batch: Vec<f32> = (sent..sent + 50).flat_map(|i| [i as f32, -(i as f32)]).collect();
            let n = writer.write(&batch[..(10_000 - sent).min(50) * 2]);
            sent += n;
            if n == 0 { std::thread::yield_now(); }
        }
        stop.store(true, Ordering::Release);
        assert_eq!(rt.join().unwrap(), 10_000);
        assert_eq!(ring.state(), AudioRingState::Live);
    }
}
