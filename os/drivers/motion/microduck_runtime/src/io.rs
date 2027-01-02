//! Core 0: who drives the duck, what they say, and what they get to see and hear.
//!
//! One station drives at a time. The first that sends something valid is it, until it has been silent
//! for [`SESSION_US`]. Anyone may stop the duck. A driver that falls silent ends its walk
//! long before that, and leaves the duck as it was.
//!
//! `DuckLinkV2` numbers no messages. On a cable none overtakes another; a link where they can must
//! put them back in order itself, or an old `Init` could follow a stop.

use crate::bridge::{refusal_bit, IoEnd, Snapshot, FIRST_COMMAND};
use crate::console::{Console, ConsolePort, View};
use crate::fragment;
use crate::media::{AudioStream, CameraStream, H264Meta, H264Stream, NoH264, Resampler};
use crate::runtime::LINK_DEADMAN_US;
use crate::usb_net::{DuckTransport, DATAGRAM};
use duck_ctl::wire::{self, kind, Message};
use makepad_os_core::net_proto::Endpoint;
use rk3566_audio::FRAME_SAMPLES;

/// A driver that was silent for so long is gone, and another may take over.
pub const SESSION_US: u64 = 1_000_000;
/// Without a picture for so long the camera has none.
const CAMERA_US: u64 = 1_000_000;
/// Datagrams taken in one call, so that a flood cannot keep the state from going out.
const RECEIVED_AT_ONCE: usize = 32;
/// Parts of a picture sent in one call.
const PARTS_AT_ONCE: usize = 4;
/// The same of an H.264 picture: a key frame of 20 KiB leaves in one call, and the state goes before each.
const H264_PARTS_AT_ONCE: usize = 16;
/// How long H.264 pictures are sent after they were last asked for.
const H264_US: u64 = 2_000_000;
/// The most time between two key frames. Nobody tells this side that a datagram got lost, and until the next key
/// frame whoever missed one sees nothing.
const H264_KEY_US: u64 = 1_000_000;
/// Between two words on what the duck's own eyes see. The newest counts, so one that is lost does no harm.
const REFLEX_US: u64 = 100_000;

/// All wrap.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IoCounters {
    pub messages: u32,
    /// Datagrams with something that is no message to the duck. What came before it counts.
    pub bad_messages: u32,
    /// Datagrams from others while somebody drives.
    pub strangers: u32,
    pub refused: u32,
    pub mic_dropped: u32,
    pub speaker_dropped: u32,
    pub pictures: u32,
    pub pictures_dropped: u32,
    pub h264_frames: u32,
    /// Too long to send, or the driver left while they were on their way.
    pub h264_dropped: u32,
}

fn add(counter: &mut u32, count: usize) {
    *counter = counter.wrapping_add(count as u32);
}

#[derive(Clone, Copy)]
struct Session {
    link: usize,
    peer: Endpoint,
    heard_us: u64,
}

#[derive(Clone, Copy)]
enum Picture {
    None,
    /// Since then.
    Asked(u64),
    /// This many bytes of the message are out.
    Sending { size: [u16; 2], sent: usize },
}

/// The H.264 stream of the driver.
#[derive(Clone, Copy, Default)]
struct Film {
    /// Pictures begin to go out before then; 0 if nobody asked.
    until_us: u64,
    /// When the next key frame is asked for.
    key_due_us: u64,
    /// Nothing but a key frame is of use to the driver.
    needs_key: bool,
    /// The picture on its way, and how many bytes of its message are out.
    sending: Option<(H264Meta, usize)>,
}

pub struct IoCore<'a> {
    end: IoEnd<'a>,
    session: Option<Session>,
    snapshot: Option<Snapshot>,
    /// The snapshot is still to go out.
    state_due: bool,
    /// Kinds that the driver is still to be told of.
    refused: u32,
    picture: Picture,
    film: Film,
    /// The driver has the microphone open.
    listens: bool,
    /// When the driver is next told what the duck's eyes see. `None` for one that never said [`Message::WakeScan`]:
    /// it may not know the answer, and would hang up.
    reflex_due_us: Option<u64>,
    picture_id: u32,
    resampler: Resampler,
    datagram: [u8; DATAGRAM],
    console: Console,
    pub counters: IoCounters,
}

impl<'a> IoCore<'a> {
    pub fn new(end: IoEnd<'a>) -> Self {
        Self {
            end, session: None, snapshot: None, state_due: false, refused: 0, picture: Picture::None, film: Film::default(), listens: false, reflex_due_us: None, picture_id: 0, resampler: Resampler::default(),
            datagram: [0; DATAGRAM], console: Console::new(), counters: IoCounters::default(),
        }
    }

    pub fn is_driven(&self) -> bool {
        self.session.is_some()
    }

    /// The motion core has reported within the deadman's time.
    fn is_moving(&self, now_us: u64) -> bool {
        self.snapshot.is_some_and(|snapshot| now_us.saturating_sub(snapshot.at_us) <= LINK_DEADMAN_US)
    }

    /// Moves everything that can move now. Call it whenever a link may have something, and every few
    /// milliseconds.
    pub fn poll(&mut self, now_us: u64, links: &mut [&mut dyn DuckTransport], audio: &mut impl AudioStream, camera: &mut impl CameraStream) {
        self.poll_with_h264(now_us, links, audio, camera, &mut NoH264);
    }

    /// [`Self::poll`] for a board with an encoder.
    pub fn poll_with_h264(
        &mut self, now_us: u64, links: &mut [&mut dyn DuckTransport], audio: &mut impl AudioStream, camera: &mut impl CameraStream, h264: &mut impl H264Stream,
    ) {
        if let Some(mut snapshot) = self.end.take() {
            // The motion core knows nothing of the sound.
            for (is_there, flag) in [(audio.has_speaker(), wire::FLAG_HAS_SPEAKER), (audio.has_mic(), wire::FLAG_OFFERS_MIC)] {
                if is_there {
                    wire::stamp_state_flags(&mut snapshot.state, flag);
                }
            }
            (self.snapshot, self.state_due) = (Some(snapshot), true);
        }
        for (link, transport) in links.iter_mut().enumerate() {
            for _ in 0..RECEIVED_AT_ONCE {
                if !transport.receive(&mut |from, datagram| self.receive(now_us, link, from, datagram, audio, camera, h264)) {
                    break;
                }
            }
        }
        self.refused |= self.end.take_refused();
        let gone = |s: &Session| now_us.saturating_sub(s.heard_us) > SESSION_US || !links.get(s.link).is_some_and(|link| link.is_up());
        if self.session.as_ref().is_some_and(gone) {
            self.close(audio, camera, h264);
        }
        if !self.listens {
            // Whoever listens next hears the present.
            audio.discard_mic();
        }
        let Some(Session { link, peer, .. }) = self.session else { return };
        if let Some(transport) = links.get_mut(link) {
            self.send(now_us, &mut **transport, &peer, audio, camera);
            self.send_film(now_us, &mut **transport, &peer, h264);
        }
    }

    pub fn poll_console(&mut self, now_us: u64, port: &mut impl ConsolePort, wifi: &str) {
        let moving = self.is_moving(now_us);
        let view = View { snapshot: self.snapshot.as_ref(), moving, driven: self.session.is_some(), counters: &self.counters, wifi };
        if self.console.poll(port, &view) {
            self.end.stop();
        }
    }

    // ---- In ----

    fn close(&mut self, audio: &mut impl AudioStream, camera: &mut impl CameraStream, h264: &mut impl H264Stream) {
        if self.session.is_some() {
            self.hush(audio);
        }
        self.listen(false, audio);
        self.end_picture(camera, false);
        if core::mem::take(&mut self.film).sending.is_some() {
            h264.release();
            add(&mut self.counters.h264_dropped, 1);
        }
        (self.session, self.refused, self.reflex_due_us) = (None, 0, None);
    }

    fn receive(
        &mut self, now_us: u64, link: usize, from: &Endpoint, datagram: &[u8], audio: &mut impl AudioStream, camera: &mut impl CameraStream, h264: &mut impl H264Stream,
    ) {
        let drives = self.session.is_some_and(|s| s.link == link && s.peer == *from);
        let free = self.session.is_none_or(|s| now_us.saturating_sub(s.heard_us) > SESSION_US);
        if !drives && free {
            self.close(audio, camera, h264);
            self.resampler = Resampler::default();
        } else if !drives {
            add(&mut self.counters.strangers, 1);
        }
        let (mut rest, mut valid) = (datagram, datagram.is_empty());
        while !rest.is_empty() {
            let Ok(Some((message, len))) = Message::decode(rest) else {
                add(&mut self.counters.bad_messages, 1);
                break;
            };
            rest = &rest[len..];
            if message == Message::EStop {
                self.end.stop();
                self.hush(audio);
            } else if message.kind() < FIRST_COMMAND {
                // Only the duck says that.
                add(&mut self.counters.bad_messages, 1);
                break;
            }
            valid = true;
            if drives || free {
                add(&mut self.counters.messages, 1);
                if !self.obey(now_us, &message, audio, camera, h264) {
                    self.refused |= refusal_bit(message.kind());
                }
            }
        }
        if valid && (drives || free) {
            self.session = Some(Session { link, peer: *from, heard_us: now_us });
        }
    }

    /// Whether the duck can do it, as far as this core knows.
    fn obey(&mut self, now_us: u64, message: &Message, audio: &mut impl AudioStream, camera: &mut impl CameraStream, h264: &mut impl H264Stream) -> bool {
        match message {
            Message::EStop => true,
            Message::Relax => {
                // It takes torque away and must not get lost.
                if !self.end.send(now_us, message) {
                    self.end.stop();
                }
                true
            }
            Message::Speaker24k(pcm) if audio.has_speaker() => {
                self.speak(pcm, audio);
                true
            }
            Message::HushSpeaker if audio.has_speaker() => {
                self.hush(audio);
                true
            }
            // To close what is not there is done.
            Message::Listen(on) if audio.has_mic() || !on => {
                self.listen(*on, audio);
                true
            }
            Message::RequestCamera if camera.is_there() => {
                if matches!(self.picture, Picture::None) {
                    self.picture = Picture::Asked(now_us);
                }
                true
            }
            Message::RequestH264 if h264.is_there() => {
                if now_us >= self.film.until_us {
                    (self.film.needs_key, self.film.key_due_us) = (true, now_us);
                }
                self.film.until_us = now_us + H264_US;
                true
            }
            Message::WakeScan => {
                self.reflex_due_us.get_or_insert(now_us);
                self.is_moving(now_us) && self.end.send(now_us, message)
            }
            // Nobody has proven which channel lights what, and no sound is stored.
            Message::Speaker24k(_) | Message::HushSpeaker | Message::Listen(_) | Message::RequestCamera | Message::RequestH264 | Message::Flashlight(_) | Message::Quack => false,
            // Without a motion core it would wait, and act when one starts.
            _ => self.is_moving(now_us) && self.end.send(now_us, message),
        }
    }

    /// What comes next is another word, without an echo of this one.
    fn hush(&mut self, audio: &mut impl AudioStream) {
        audio.hush_speaker();
        self.resampler = Resampler::default();
    }

    /// A driver may say it again.
    fn listen(&mut self, on: bool, audio: &mut impl AudioStream) {
        if on == self.listens {
            return;
        }
        self.listens = on;
        audio.set_listening(on);
        if !on {
            audio.discard_mic();
        }
    }

    fn speak(&mut self, pcm: &[[u8; 2]], audio: &mut impl AudioStream) {
        // As many as 96 inputs make.
        let mut samples = [0; 64];
        for part in pcm.chunks(96) {
            let mut count = 0;
            for sample in part.iter().filter_map(|bytes| self.resampler.push(i16::from_le_bytes(*bytes))) {
                samples[count] = sample;
                count += 1;
            }
            let taken = audio.play(&samples[..count]);
            add(&mut self.counters.speaker_dropped, count.saturating_sub(taken));
        }
    }

    // ---- Out ----

    /// What matters most goes first, as the link may take only some of it.
    fn send(&mut self, now_us: u64, link: &mut dyn DuckTransport, to: &Endpoint, audio: &mut impl AudioStream, camera: &mut impl CameraStream) {
        if let Some(snapshot) = self.snapshot.as_ref().filter(|_| self.state_due) {
            // One that finds no room goes next time, or a newer one in its place.
            self.state_due = !link.send(to, &snapshot.state);
            if self.reflex_due_us.is_some_and(|due| now_us >= due) && link.send(to, &snapshot.reflex) {
                self.reflex_due_us = Some(now_us + REFLEX_US);
            }
        }
        while self.refused != 0 {
            let bit = self.refused.trailing_zeros();
            if !self.send_message(link, to, &Message::Refused(FIRST_COMMAND + bit as u8)) {
                break;
            }
            self.refused &= !(1 << bit);
            add(&mut self.counters.refused, 1);
        }
        let mut samples = [0; FRAME_SAMPLES];
        while self.listens && audio.read_mic(&mut samples) {
            let pcm = samples.map(i16::to_le_bytes);
            if !self.send_message(link, to, &Message::Mic16k(&pcm)) {
                add(&mut self.counters.mic_dropped, 1);
            }
        }
        self.send_picture(now_us, link, to, camera);
    }

    fn send_message(&mut self, link: &mut dyn DuckTransport, to: &Endpoint, message: &Message) -> bool {
        message.encode_into(&mut self.datagram).is_ok_and(|len| link.send(to, &self.datagram[..len]))
    }

    fn end_picture(&mut self, camera: &mut impl CameraStream, whole: bool) {
        if let Picture::Sending { .. } = self.picture {
            camera.release();
            add(if whole { &mut self.counters.pictures } else { &mut self.counters.pictures_dropped }, 1);
        }
        self.picture = Picture::None;
    }

    /// Sends the next parts of a message that is `total` bytes long, of which `sent` are out, and returns how many are
    /// out then. It begins with `front`, and `read` copies what comes after that.
    fn send_parts(
        &mut self, link: &mut dyn DuckTransport, to: &Endpoint, most: usize, front: &[u8], total: usize, mut sent: usize, mut read: impl FnMut(usize, &mut [u8]),
    ) -> usize {
        for _ in 0..most {
            let len = fragment::PART.min(total - sent);
            let (header, part) = self.datagram.split_at_mut(fragment::HEADER);
            let Some(header) = header.first_chunk_mut() else { break };
            fragment::put_header(header, self.picture_id, total as u32, sent as u32);
            let mut bytes = &mut part[..len];
            if sent == 0 {
                // There is more to the message than its front, so this part is longer than that.
                let (begin, after) = bytes.split_at_mut(front.len());
                begin.copy_from_slice(front);
                bytes = after;
            }
            read(sent.saturating_sub(front.len()), bytes);
            if !link.send(to, &self.datagram[..fragment::HEADER + len]) {
                break;
            }
            sent += len;
            if sent == total {
                break;
            }
        }
        sent
    }

    fn send_picture(&mut self, now_us: u64, link: &mut dyn DuckTransport, to: &Endpoint, camera: &mut impl CameraStream) {
        if let Picture::Asked(since_us) = self.picture {
            // The parts of two messages must not mix.
            if self.film.sending.is_some() {
                return;
            }
            if let Some(size) = camera.hold() {
                self.picture_id = self.picture_id.wrapping_add(1);
                self.picture = Picture::Sending { size, sent: 0 };
            } else if now_us.saturating_sub(since_us) > CAMERA_US {
                self.picture = Picture::None;
                self.refused |= refusal_bit(kind::REQUEST_CAMERA);
            }
        }
        let Picture::Sending { size: [width, height], sent } = self.picture else { return };
        let payload = 4 + 3 * usize::from(width) * usize::from(height);
        if payload == 4 || payload > wire::MAX_PAYLOAD {
            return self.end_picture(camera, false);
        }
        let [a, b, c, d] = (payload as u32).to_le_bytes();
        let ([w, w_high], [h, h_high]) = (width.to_le_bytes(), height.to_le_bytes());
        let front = [b'D', b'K', wire::VERSION, kind::CAMERA, a, b, c, d, w, w_high, h, h_high];
        let total = wire::HEADER + payload;
        let sent = self.send_parts(link, to, PARTS_AT_ONCE, &front, total, sent, |at, out| camera.read(at, out));
        if sent == total {
            return self.end_picture(camera, true);
        }
        self.picture = Picture::Sending { size: [width, height], sent };
    }

    /// Goes on with the H.264 picture under way, or begins the next. Also one that fits in a datagram goes as a part:
    /// the parts' numbers tell the driver when it missed one.
    fn send_film(&mut self, now_us: u64, link: &mut dyn DuckTransport, to: &Endpoint, h264: &mut impl H264Stream) {
        let (frame, sent) = match self.film.sending {
            Some(sending) => sending,
            None => {
                if now_us >= self.film.until_us {
                    return;
                }
                if now_us >= self.film.key_due_us {
                    h264.request_keyframe();
                    self.film.key_due_us = now_us + H264_KEY_US;
                }
                if matches!(self.picture, Picture::Sending { .. }) {
                    return;
                }
                let Some(frame) = h264.hold() else { return };
                if frame.width == 0 || frame.height == 0 || !(1..=wire::MAX_PAYLOAD - wire::H264_HEAD).contains(&frame.len) {
                    h264.release();
                    h264.request_keyframe();
                    (self.film.needs_key, self.film.key_due_us) = (true, now_us + H264_KEY_US);
                    add(&mut self.counters.h264_dropped, 1);
                    return;
                }
                if frame.keyframe {
                    (self.film.needs_key, self.film.key_due_us) = (false, now_us + H264_KEY_US);
                } else if self.film.needs_key {
                    return h264.release();
                }
                self.picture_id = self.picture_id.wrapping_add(1);
                (frame, 0)
            }
        };
        let payload = wire::H264_HEAD + frame.len;
        let mut front = [0; wire::HEADER + wire::H264_HEAD];
        let (header, head) = front.split_at_mut(wire::HEADER);
        let [a, b, c, d] = (payload as u32).to_le_bytes();
        header.copy_from_slice(&[b'D', b'K', wire::VERSION, kind::H264, a, b, c, d]);
        head.copy_from_slice(&wire::h264_head(frame.width, frame.height, if frame.keyframe { wire::H264_KEY } else { 0 }, frame.pts_ms));
        let total = wire::HEADER + payload;
        let sent = self.send_parts(link, to, H264_PARTS_AT_ONCE, &front, total, sent, |at, out| h264.read(at, out));
        self.film.sending = (sent < total).then_some((frame, sent));
        if sent == total {
            h264.release();
            add(&mut self.counters.h264_frames, 1);
        }
    }
}
