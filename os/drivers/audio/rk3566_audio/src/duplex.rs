//! The 20 ms audio frames between the robot and the desktop.
//!
//! | Bytes | Field |
//! |---|---|
//! | 0 | [`WIRE_VERSION`] |
//! | 1 | flags: 0 speaker active, 1 samples are missing in this frame or right before it |
//! | 2 - 3 | samples, 320 |
//! | 4 - 7 | sequence number, wraps |
//! | 8 - 647 | mono `i16` at 16 kHz |
//!
//! Everything is little-endian. Both directions use the same frame.

use crate::ring::{Consumer, Producer};
use crate::{AudioError, FRAME_SAMPLES};

pub const WIRE_VERSION: u8 = 1;
pub const HEADER_BYTES: usize = 8;
pub const FRAME_BYTES: usize = HEADER_BYTES + 2 * FRAME_SAMPLES;
pub const FLAG_SPEAKER_ACTIVE: u8 = 1 << 0;
pub const FLAG_GAP: u8 = 1 << 1;

/// The most lost speaker frames that silence replaces. It keeps the timing; a longer gap is shortened.
const MAX_FILLED_FRAMES: u32 = 5;
/// Up to this far behind, a frame is late. From farther behind it may be a sender that has started
/// again, or an old frame that the network held back.
const LATE_FRAMES: u32 = 50;
/// A sender has started again once this many frames came in sequence from far behind, 100 ms, with
/// no frame of the old stream queued in between. After that, a jump of [`LATE_FRAMES`] or more to
/// where the old stream was needs such a run too.
const RESTART_RUN: u32 = 5;
/// The fades at both edges of a gap: 2 ms.
const EDGE_SAMPLES: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpeakerPush {
    /// Queued, after this many lost frames.
    Queued { lost: u32 },
    /// A duplicate, older than what was queued already, or not yet proven to be a new start. Dropped.
    Late,
    /// The ring has no room for a whole frame. Nothing was queued: offer the frame again later, or
    /// drop it, and the next one treats it as lost.
    Full,
}

/// Both ends of the link, owned by the network side.
#[derive(Default)]
pub struct AudioDuplexFramer {
    mic_sequence: u32,
    speaker_was_active: bool,
    speaker_next: Option<u32>,
    /// A possible new start: the sequence number that would continue it, and its frames so far.
    restart: Option<(u32, u32)>,
    /// Where the farthest stream before a restart ended. Its delayed frames look like a jump ahead.
    replaced: Option<u32>,
    speaker_last_sample: i16,
}

impl AudioDuplexFramer {
    pub const fn new() -> Self {
        Self { mic_sequence: 0, speaker_was_active: false, speaker_next: None, restart: None, replaced: None, speaker_last_sample: 0 }
    }

    /// Packs the next 20 ms of the microphone into `out`, or returns `false` if they are not there
    /// yet. `speaker_active` is the flag that [`crate::SpeakerPath`] keeps. The frame carries it if
    /// the speaker was active at its start or its end.
    pub fn pack_mic<const N: usize>(&mut self, mic: &mut Consumer<'_, N>, speaker_active: bool, out: &mut [u8; FRAME_BYTES]) -> bool {
        let (header, payload) = out.split_at_mut(HEADER_BYTES);
        if !mic.read_exact(FRAME_SAMPLES, |i, sample| payload[2 * i..][..2].copy_from_slice(&sample.to_le_bytes())) {
            return false;
        }
        let mut flags = 0;
        if speaker_active || self.speaker_was_active {
            flags |= FLAG_SPEAKER_ACTIVE;
        }
        if mic.take_gap() {
            flags |= FLAG_GAP;
        }
        header[0] = WIRE_VERSION;
        header[1] = flags;
        header[2..4].copy_from_slice(&(FRAME_SAMPLES as u16).to_le_bytes());
        header[4..8].copy_from_slice(&self.mic_sequence.to_le_bytes());
        self.speaker_was_active = speaker_active;
        self.mic_sequence = self.mic_sequence.wrapping_add(1);
        true
    }

    /// Queues one received frame for the speaker. Frames lost just before it become silence with
    /// soft edges, unless the queue has run dry already: then the speaker path has faded out itself,
    /// and more silence would only add delay.
    pub fn unpack_speaker<const N: usize>(&mut self, frame: &[u8], speaker: &mut Producer<'_, N>) -> Result<SpeakerPush, AudioError> {
        let (sequence, payload) = parse(frame)?;
        let mut replaced = self.replaced;
        let lost = match self.speaker_next {
            None => 0,
            Some(next) if is_from(sequence, next) => {
                let ahead = sequence.wrapping_sub(next);
                let stale = ahead >= LATE_FRAMES && replaced.is_some_and(|end| !is_from(sequence, end.wrapping_add(LATE_FRAMES)));
                if stale && !self.confirms_run(sequence) {
                    return Ok(SpeakerPush::Late);
                }
                ahead
            }
            Some(next) => {
                if next.wrapping_sub(sequence) <= LATE_FRAMES || !self.confirms_run(sequence) {
                    return Ok(SpeakerPush::Late);
                }
                replaced = replaced.filter(|end| is_from(*end, next)).or(Some(next));
                0
            }
        };
        if speaker.free() < FRAME_SAMPLES {
            return Ok(SpeakerPush::Full);
        }
        let room = speaker.free() / FRAME_SAMPLES - 1;
        let filled = if speaker.is_empty() { 0 } else { room.min(lost.min(MAX_FILLED_FRAMES) as usize) * FRAME_SAMPLES };
        let last = self.speaker_last_sample;
        speaker.push((0..filled).map(|i| fade(last, EDGE_SAMPLES.saturating_sub(i + 1))));
        let rise = if filled == 0 { EDGE_SAMPLES } else { 0 };
        speaker.push((0..FRAME_SAMPLES).map(|i| {
            let sample = i16::from_le_bytes([payload[2 * i], payload[2 * i + 1]]);
            fade(sample, (rise + i).min(EDGE_SAMPLES))
        }));
        self.speaker_last_sample = i16::from_le_bytes([payload[2 * FRAME_SAMPLES - 2], payload[2 * FRAME_SAMPLES - 1]]);
        self.speaker_next = Some(sequence.wrapping_add(1));
        self.restart = None;
        self.replaced = replaced;
        Ok(SpeakerPush::Queued { lost })
    }

    /// Whether this frame from far away completes a run of [`RESTART_RUN`]. If the ring then has no
    /// room for it, the same frame completes the run again.
    fn confirms_run(&mut self, sequence: u32) -> bool {
        let run = match self.restart {
            Some((next, run)) if sequence == next => run + 1,
            // A duplicate inside the run.
            Some((next, _)) if sequence.wrapping_add(1) == next => return false,
            _ => 1,
        };
        if run >= RESTART_RUN {
            return true;
        }
        self.restart = Some((sequence.wrapping_add(1), run));
        false
    }
}

/// Whether `sequence` is `start` or comes after it, on numbers that wrap.
fn is_from(sequence: u32, start: u32) -> bool {
    sequence.wrapping_sub(start) < 1 << 31
}

/// The sequence number and samples of a well-formed frame.
fn parse(frame: &[u8]) -> Result<(u32, &[u8]), AudioError> {
    let Some((header, payload)) = frame.split_first_chunk::<HEADER_BYTES>() else {
        return Err(AudioError::BadFrame);
    };
    let [version, _, count_low, count_high, sequence @ ..] = *header;
    if version != WIRE_VERSION
        || usize::from(u16::from_le_bytes([count_low, count_high])) != FRAME_SAMPLES
        || payload.len() != 2 * FRAME_SAMPLES
    {
        return Err(AudioError::BadFrame);
    }
    Ok((u32::from_le_bytes(sequence), payload))
}

/// `sample` at `level` of [`EDGE_SAMPLES`].
fn fade(sample: i16, level: usize) -> i16 {
    (i32::from(sample) * level as i32 / EDGE_SAMPLES as i32) as i16
}
