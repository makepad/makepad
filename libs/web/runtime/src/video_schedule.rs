//! A local display can keep advancing already decoded pictures while the page
//! thread is inside script or layout. The media element owns the lead. A seek,
//! pause, reschedule or source change revokes it without waiting for the UI.

#![forbid(unsafe_code)]

use super::{MediaPlayerState, VideoFrameSurface, AUDIO_INTERPOLATION_NS, EARLY_PRESENT_TOLERANCE_NS, MEDIA_POLL};
use std::sync::{atomic::{AtomicBool, AtomicUsize, Ordering}, Arc, Weak};
use std::time::{Duration, Instant};
use makepad_web_types::media::{AudioClockSnapshot, PlaybackClock, MIXER_SAMPLE_RATE};

struct Picture {
    frame: VideoFrameSurface,
    shown: AtomicBool,
}

pub(super) struct DecodedLead {
    wall: Instant,
    media_ns: i64,
    rate: f64,
    pictures: Vec<Picture>,
    local_display: AtomicBool,
    cursor: AtomicUsize,
    audio: Option<Arc<dyn PlaybackClock>>,
    generation: u64,
}

const REVOKED: usize = usize::MAX;

impl DecodedLead {
    fn latest(&self, cursor: usize) -> Option<&VideoFrameSurface> {
        self.pictures.get(cursor.checked_sub(1)?).map(|p| &p.frame)
    }

    fn was_shown(&self, cursor: usize, frame: &VideoFrameSurface) -> bool {
        let i = self.pictures.partition_point(|p| p.frame.pts_ns < frame.pts_ns);
        i < cursor && self.pictures.get(i).is_some_and(|p| p.frame.frame_id == frame.frame_id && p.shown.load(Ordering::Acquire))
    }
}

/// A cursor into one element's current decoded lead. A weak reference lets the
/// decoder reclaim every queued surface even when the tab stops receiving ticks.
#[derive(Clone, Debug, Default)]
pub struct VideoSchedule {
    lead: Weak<DecodedLead>,
}

impl PartialEq for VideoSchedule {
    fn eq(&self, other: &Self) -> bool { self.lead.ptr_eq(&other.lead) }
}
impl Eq for VideoSchedule {}

impl VideoSchedule {
    pub fn active(&self) -> bool { self.lead.strong_count() != 0 }

    /// Earliest wall time for the next picture. The mixer can delay it, in
    /// which case the same deadline stays due until `take_due` advances.
    pub fn next_due(&self) -> Option<Instant> {
        let lead = self.lead.upgrade()?;
        if !lead.rate.is_finite() || lead.rate <= 0. { return None; }
        let picture = lead.pictures.get(lead.cursor.load(Ordering::Acquire))?;
        let remaining = picture.frame.pts_ns.saturating_sub(lead.media_ns)
            .saturating_sub(EARLY_PRESENT_TOLERANCE_NS);
        let ns = (remaining.max(0) as f64 / lead.rate).ceil() as u64;
        lead.wall.checked_add(Duration::from_nanos(ns))
    }

    /// Take at most one picture on a display tick, skipping superseded ones.
    pub fn take_due(&mut self, now: Instant) -> Option<VideoFrameSurface> {
        let lead = self.lead.upgrade()?;
        let advance = (now.saturating_duration_since(lead.wall).as_nanos() as f64 * lead.rate) as i64;
        let mut deadline = lead.media_ns.saturating_add(advance).saturating_add(EARLY_PRESENT_TOLERANCE_NS);
        if let Some(clock) = &lead.audio {
            let audio = clock.snapshot();
            if audio.generation != lead.generation {
                lead.local_display.store(false, Ordering::Relaxed);
                return None;
            }
            if !audio.drained_eos {
                deadline = deadline.min(audio.played_pts_ns.saturating_add(AUDIO_INTERPOLATION_NS));
            }
        }
        // Serialized sites and clients that ignore the schedule never
        // acknowledge it. They still need a site turn on each display tick.
        if !lead.local_display.load(Ordering::Relaxed) {
            lead.local_display.store(true, Ordering::Relaxed);
        }
        let start = lead.cursor.load(Ordering::Acquire);
        let mut next = start;
        let mut due = None;
        while let Some(p) = lead.pictures.get(next).filter(|p| p.frame.pts_ns <= deadline) {
            next += 1;
            due = Some(p);
        }
        let picture = due?;
        // Retirement and display compete for the same cursor. A display that
        // loses to a pause or seek cannot publish its old picture.
        picture.shown.store(true, Ordering::Relaxed);
        lead.cursor.compare_exchange(start, next, Ordering::AcqRel, Ordering::Acquire).ok()?;
        if next == lead.pictures.len() { self.lead = Weak::new(); }
        Some(picture.frame.clone())
    }
}

impl MediaPlayerState {
    // The real-time mixer never signals from its render callback. The final
    // packet may extend past the movie duration or finish before the video.
    fn surface_wake_delay(&self, audio: Option<AudioClockSnapshot>) -> Duration {
        let rate = self.clock_rate();
        let mut delay = super::TIMEUPDATE_INTERVAL_NS as f64 / rate.max(1.0);
        if self.audio_eos_sent && rate > 0.0 {
            if let Some(s) = audio.filter(|s| s.buffered_frames != 0 || s.drained_eos) {
                let queued_ns = f64::from(s.buffered_frames) * 1e9 / f64::from(MIXER_SAMPLE_RATE);
                delay = delay.min(queued_ns / rate);
            } else if let Some(end) = self.duration_ns {
                let position = audio.map_or(self.current_time_ns, |s| s.played_pts_ns);
                if end > position { delay = delay.min(end.saturating_sub(position) as f64 / rate); }
            }
        }
        Duration::from_nanos(delay.ceil() as u64)
    }

    /// Leave at least one full picture in reserve for the next site render.
    /// A pause, seek or video callback retires the schedule immediately.
    pub(super) fn local_display_delay(&self) -> Option<Duration> {
        if let Some(surface) = &self.surface {
            if self.seeking || self.stalled || !(self.video_suspended || matches!(surface.presenter, super::VideoPresenter::Compositor)) {
                return None;
            }
            let audio = if surface.has_audio && self.audio_eos_sent { self.audio_snapshot() } else { None };
            return Some(self.surface_wake_delay(audio));
        }
        let lead = self.schedule.as_ref()?;
        if !lead.local_display.load(Ordering::Relaxed) || Arc::weak_count(lead) == 0 { return None; }
        let refill = lead.pictures.len().checked_sub(2)?;
        if lead.cursor.load(Ordering::Acquire) > refill { return None; }
        let until = lead.pictures[refill].frame.pts_ns.saturating_sub(self.current_time_ns)
            .saturating_sub(EARLY_PRESENT_TOLERANCE_NS);
        if until <= 0 { return None; }
        // Keep feeding the mixer even on sparse video or a slow playback rate.
        let ns = (until.min(AUDIO_INTERPOLATION_NS) as f64 / lead.rate) as u64;
        let delay = Duration::from_nanos(ns);
        (delay > MEDIA_POLL).then_some(delay)
    }

    fn scheduled_picture(&self) -> Option<&VideoFrameSurface> {
        self.schedule.as_ref().and_then(|s| s.latest(s.cursor.load(Ordering::Acquire)))
    }

    pub(super) fn display_time_ns(&self) -> i64 {
        if let Some(surface) = &self.surface {
            if self.seeking { return self.current_time_ns; }
            let mut time = self.current_time_ns;
            // Script may still be in the same turn in which the mixer advanced.
            // A hidden element holds its picture while the mixer keeps playing.
            if !self.stalled && (matches!(surface.clock, super::SinkClockMode::Audio { .. })
                || (self.video_suspended && surface.has_audio))
            {
                if let Some(snapshot) = self.audio_snapshot() { time = time.max(snapshot.played_pts_ns); }
            }
            if !self.video_suspended {
                if let Some(frame) = surface.control.displayed_picture() { time = time.max(frame.pts_ns); }
            }
            return self.duration_ns.filter(|d| *d > 0).map_or(time, |end| time.min(end));
        }
        self.scheduled_picture().map_or(self.current_time_ns, |frame| self.current_time_ns.max(frame.pts_ns))
    }

    /// Include compositor progress before the next site render reconciles
    /// it. Reading the playback quality must not retire a running schedule.
    pub(super) fn video_frame_counts(&self) -> (u32, u32) {
        if let Some(surface) = &self.surface {
            let counts = surface.control.counts();
            let count = |n: u64| n.min(u64::from(u32::MAX)) as u32;
            return (count(counts.presented.saturating_add(counts.skipped)), count(counts.skipped));
        }
        let total = self.presented_video_frames.saturating_add(self.dropped_video_frames);
        let Some(lead) = &self.schedule else { return (total, self.dropped_video_frames) };
        let past = &lead.pictures[..lead.cursor.load(Ordering::Acquire)];
        let missed = past.iter().filter(|p| !p.shown.load(Ordering::Relaxed)).count();
        (total.saturating_add(past.len() as u32), self.dropped_video_frames.saturating_add(missed as u32))
    }

    pub(super) fn displayed_picture(&self) -> Option<&VideoFrameSurface> {
        self.scheduled_picture().or(self.current_frame.as_ref())
    }

    fn count_past_picture(&mut self, shown: bool) {
        let count = if shown { &mut self.presented_video_frames } else { &mut self.dropped_video_frames };
        *count = count.saturating_add(1);
    }

    /// Revoke before counting skipped pictures. The display may have
    /// advanced since the page selected a picture or scheduled a pause.
    fn finish_schedule(&mut self, mut skip: usize) -> Option<u64> {
        let lead = self.schedule.take();
        let cursor = lead.as_ref().map_or(0, |s| s.cursor.swap(REVOKED, Ordering::AcqRel));
        let latest = lead.as_ref().and_then(|s| s.latest(cursor));
        while let Some(frame) = self.decoded_queue.front() {
            if skip == 0 && latest.is_none_or(|last| frame.pts_ns >= last.pts_ns) { break; }
            let shown = lead.as_ref().is_some_and(|s| s.was_shown(cursor, frame));
            self.decoded_queue.pop_front();
            self.count_past_picture(shown);
            skip = skip.saturating_sub(1);
        }
        let latest = latest?;
        if self.current_time_ns < latest.pts_ns { self.advance_playback(latest.pts_ns); }
        Some(latest.frame_id)
    }

    pub(super) fn retire_schedule(&mut self) {
        if self.surface.is_some() {
            let shown = self.display_time_ns();
            if shown > self.current_time_ns { self.advance_playback(shown); }
            return;
        }
        let Some(id) = self.finish_schedule(0) else { return };
        if self.decoded_queue.front().is_some_and(|f| f.frame_id == id) {
            self.current_frame = self.decoded_queue.pop_front();
            self.count_past_picture(true);
        }
    }

    pub(super) fn take_picture(&mut self, index: usize) -> Option<VideoFrameSurface> {
        self.finish_schedule(index);
        self.decoded_queue.pop_front()
    }

    pub(super) fn picture_due(&mut self) -> Option<usize> {
        let deadline = self.current_time_ns.saturating_add(EARLY_PRESENT_TOLERANCE_NS);
        let index = self.decoded_queue.partition_point(|f| f.pts_ns <= deadline).checked_sub(1)?;
        // A background player might never get a render turn. Prune expired
        // pictures once the playhead passes the entire display schedule.
        if index > 0 && self.schedule.as_ref().and_then(|s| s.pictures.last())
            .is_none_or(|p| p.frame.pts_ns < self.decoded_queue[index].pts_ns)
        {
            self.retire_schedule();
            while self.decoded_queue.get(1).is_some_and(|f| f.pts_ns <= deadline) {
                self.decoded_queue.pop_front();
                self.count_past_picture(false);
            }
            return Some(0);
        }
        Some(index)
    }

    pub(super) fn schedule_pictures(&mut self, current: &VideoFrameSurface, now: Instant, buffered_end: Option<i64>, audio: Option<Arc<dyn PlaybackClock>>) -> VideoSchedule {
        debug_assert!(self.schedule.is_none());
        let Some(end_ns) = buffered_end else { return VideoSchedule::default() };
        if self.paused || self.seeking || self.ended || self.stalled || !self.vfc_callbacks.is_empty() {
            return VideoSchedule::default();
        }
        // Only the contiguous, same-size lead already held by the decoder.
        // Changes in intrinsic size and script callbacks need a site turn.
        let mut previous = current;
        let mut pictures = Vec::new();
        let limit = self.last_audio_pts_ns.filter(|_| audio.is_none())
            .map_or(i64::MAX, |pts| pts.saturating_add(AUDIO_INTERPOLATION_NS));
        for f in &self.decoded_queue {
            let end = previous.pts_ns.saturating_add(previous.duration_ns);
            if f.pts_ns <= previous.pts_ns || f.pts_ns >= end_ns || f.pts_ns > limit || f.pts_ns > end.saturating_add(EARLY_PRESENT_TOLERANCE_NS)
                || f.display_size() != current.display_size()
            {
                break;
            }
            pictures.push(Picture { frame: f.clone(), shown: AtomicBool::new(false) });
            previous = f;
        }
        if pictures.is_empty() { return VideoSchedule::default(); }
        let lead = Arc::new(DecodedLead {
            wall: now, media_ns: self.current_time_ns, rate: self.playback_rate, pictures,
            local_display: AtomicBool::new(false), cursor: AtomicUsize::new(0), audio, generation: self.seek_generation,
        });
        let schedule = VideoSchedule { lead: Arc::downgrade(&lead) };
        self.schedule = Some(lead);
        schedule
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{sync_session_playback_state, VideoHandle};
    use makepad_web_types::media::{VideoColorSpace, VideoFrameBacking, VideoPixelLayout};

    fn frame(i: u64) -> VideoFrameSurface {
        VideoFrameSurface {
            frame_id: i + 1, pts_ns: (i * 1_000_000_000 / 24) as i64, duration_ns: 41_666_667,
            width: 2, height: 2, orientation: Default::default(), layout: VideoPixelLayout::CpuNv12,
            color: VideoColorSpace::BT709, backing: VideoFrameBacking::CpuBytes(Arc::new(vec![0; 6])),
            lease: None,
        }
    }

    #[test]
    fn surface_wake_tracks_the_last_audio_block_across_movie_end() {
        let mut p = MediaPlayerState::new(VideoHandle(1), false);
        p.duration_ns = Some(8_000_000_000);
        let mut audio = AudioClockSnapshot { played_pts_ns: 8_010_666_666, buffered_frames: 447, ..Default::default() };
        assert_eq!(p.surface_wake_delay(Some(audio)), Duration::from_millis(250));
        p.audio_eos_sent = true;
        assert_eq!(p.surface_wake_delay(Some(audio)), Duration::from_nanos(9_312_500));
        audio.played_pts_ns = 7_000_000_000;
        p.playback_rate = 0.5;
        assert_eq!(p.surface_wake_delay(Some(audio)), Duration::from_nanos(18_625_000));
        p.playback_rate = 2.0;
        assert_eq!(p.surface_wake_delay(Some(audio)), Duration::from_nanos(4_656_250));
        audio.buffered_frames = 0;
        assert_eq!(p.surface_wake_delay(Some(audio)), Duration::from_millis(125), "awaiting decoder EOS");
        audio.drained_eos = true;
        assert_eq!(p.surface_wake_delay(Some(audio)), Duration::ZERO, "drained during the page turn");
        p.current_time_ns = 7_960_000_000;
        assert_eq!(p.surface_wake_delay(None), Duration::from_millis(20), "remaining video");
    }

    #[test]
    fn paced_video_keeps_the_first_eligible_vsync_even_with_timer_slack() {
        let start = Instant::now();
        // A 24 fps picture lasts 2.5 periods at 60 Hz. With the 1.5-period
        // margin an on-time timer can still request every display tick.
        for (hz, late_periods, expected_pulses) in [
            (60u64, 0., 30), (120, 0., 36), (240, 0., 24),
            (60, 0.5, 24), (120, 0.5, 24), (240, 0.5, 24),
        ] {
            let tick = |i: u64| start + Duration::from_nanos(i * 1_000_000_000 / hz);
            let margin = Duration::from_secs_f64(1.5 / hz as f64);
            let slack = Duration::from_secs_f64(late_periods / hz as f64);
            let mut p = MediaPlayerState::new(VideoHandle(1), false);
            p.paused = false;
            p.decoded_queue.extend((1..=12).map(frame));
            let mut display = p.schedule_pictures(&frame(0), start, Some(1_000_000_000), None);
            let mut pulses = 0;
            let mut shown = 0;
            for i in 1..=hz / 2 {
                let Some(due) = display.next_due() else { break };
                let now = tick(i);
                if now <= due - margin + slack { continue; }
                pulses += 1;
                let picture = display.take_due(now);
                if now < due {
                    assert!(picture.is_none());
                } else {
                    assert!(tick(i - 1) < due, "missed a {hz} Hz display tick");
                    shown += 1;
                    assert_eq!(picture, Some(frame(shown)));
                }
            }
            assert_eq!(shown, 12);
            assert_eq!(pulses, expected_pulses, "{hz} Hz, {late_periods} periods late");
            assert_eq!(display.next_due(), None);
        }
    }

    #[test]
    fn an_overdue_picture_is_ready_at_the_anchor_but_a_stopped_clock_has_no_wake() {
        let start = Instant::now();
        let mut p = MediaPlayerState::new(VideoHandle(1), false);
        p.decoded_queue.push_back(frame(1));
        p.current_time_ns = frame(1).pts_ns;
        let install = |p: &mut MediaPlayerState| p.schedule_pictures(&frame(0), start, Some(1_000_000_000), None);
        assert_eq!(install(&mut p).next_due(), None, "paused");
        p.paused = false;
        for rate in [0., -1., f64::NAN, f64::INFINITY] {
            p.playback_rate = rate;
            assert_eq!(install(&mut p).next_due(), None);
            p.retire_schedule();
        }
        p.playback_rate = 1.;
        let mut display = install(&mut p);
        assert_eq!(display.next_due(), Some(start));
        assert_eq!(display.take_due(start), Some(frame(1)));
        assert_eq!(display.next_due(), None);
    }

    #[test]
    fn local_video_turns_for_a_quarter_second_of_buffered_pictures() {
        use super::super::{MediaPlaybackHost, NodeId, RuntimeConfig};
        let node = NodeId(std::num::NonZeroU32::MIN);
        for hz in [60, 120, 240] {
            for local in [false, true] {
                let mut host = MediaPlaybackHost::new(&RuntimeConfig::default());
                let mut player = MediaPlayerState::new(VideoHandle(1), false);
                player.paused = false;
                player.decoded_queue.extend((1..=6).map(frame));
                let start = Instant::now();
                let mut display = player.schedule_pictures(&frame(0), start, Some(1_000_000_000), None);
                host.players.insert(node, player);
                // Like the site worker, rearm the deadline and publish the
                // display request after each timer or render turn.
                let mut render = host.needs_display_turn();
                let mut deadline = host.next_wakeup(0).unwrap();
                let (mut polls, mut renders) = (0, 0);
                let mut ids = Vec::new();
                for tick in 1..=hz / 4 {
                    let elapsed = Duration::from_nanos(tick * 1_000_000_000 / hz);
                    while deadline < elapsed {
                        polls += 1;
                        let ns = deadline.as_nanos() as u64;
                        host.players.get_mut(&node).unwrap().advance_playback(ns as i64);
                        render = host.needs_display_turn();
                        deadline += host.next_wakeup(ns).unwrap();
                    }
                    if local {
                        if let Some(f) = display.take_due(start + elapsed) { ids.push(f.frame_id); }
                    }
                    if render {
                        renders += 1;
                        let ns = elapsed.as_nanos() as u64;
                        host.players.get_mut(&node).unwrap().advance_playback(ns as i64);
                        render = host.needs_display_turn();
                        deadline = elapsed + host.next_wakeup(ns).unwrap();
                    }
                }
                if local {
                    assert_eq!(ids, [2, 3, 4, 5, 6, 7]);
                    assert!(polls + renders < hz / 4, "{hz} Hz: {polls} polls and {renders} renders");
                    assert!(render, "the page was asked to refill before the schedule expired");
                } else {
                    assert_eq!(renders, hz / 4, "ordinary render turns without a compositor");
                }
                eprintln!("{hz} Hz, local={local}: {polls} timer polls, {renders} page renders");
            }
        }
    }

    #[test]
    fn compositor_advances_during_a_long_site_turn_and_counts_only_shown_frames() {
        let start = Instant::now();
        for hz in [60, 120, 240] {
            let mut p = MediaPlayerState::new(VideoHandle(1), false);
            p.paused = false;
            p.decoded_queue.extend((1..=12).map(frame));
            let mut display = p.schedule_pictures(&frame(0), start, Some(1_000_000_000), None);
            let mut ids = Vec::new();
            for tick in 0..=hz / 2 {
                let now = start + Duration::from_nanos(tick * 1_000_000_000 / hz);
                if let Some(f) = display.take_due(now) { ids.push(f.frame_id); }
                assert!(display.take_due(now).is_none());
            }
            assert_eq!(ids, [2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13]);
            assert!(!display.active());
            p.current_time_ns = 500_000_000;
            let index = p.picture_due().unwrap();
            assert_eq!(p.take_picture(index), Some(frame(12)));
            assert_eq!((p.presented_video_frames, p.dropped_video_frames), (11, 0));
        }
    }

    #[test]
    fn late_site_commit_never_rewinds_the_screen() {
        let start = Instant::now();
        let mut p = MediaPlayerState::new(VideoHandle(1), false);
        p.paused = false;
        p.decoded_queue.extend((1..=6).map(frame));
        let mut display = p.schedule_pictures(&frame(0), start, Some(1_000_000_000), None);
        p.current_time_ns = 43_000_000;
        let index = p.picture_due().unwrap();
        // A late timer missed two pictures. One pulse catches up and the
        // next deadline still follows the original clock.
        let late = start + Duration::from_millis(130);
        assert!(display.next_due().unwrap() < late);
        assert_eq!(display.take_due(late), Some(frame(3)));
        assert!(display.next_due().unwrap() > late);
        assert_eq!(p.video_frame_counts(), (3, 2));
        assert_eq!(p.display_time_ns(), frame(3).pts_ns);
        assert_eq!(p.take_picture(index), Some(frame(3)));
        assert_eq!(p.current_time_ns, frame(3).pts_ns);
        assert_eq!((p.presented_video_frames, p.dropped_video_frames), (0, 2));
        assert!(!display.active());
    }

    #[test]
    fn live_mixer_allows_advance_but_only_for_the_current_seek() {
        use makepad_web_types::media::AudioClockSnapshot;
        use std::sync::atomic::AtomicI64;
        struct Clock(AtomicI64);
        impl PlaybackClock for Clock {
            fn snapshot(&self) -> AudioClockSnapshot {
                AudioClockSnapshot { played_pts_ns: self.0.load(Ordering::Acquire), generation: 7, ..Default::default() }
            }
        }
        let start = Instant::now();
        let mut p = MediaPlayerState::new(VideoHandle(1), false);
        p.paused = false;
        p.seek_generation = 7;
        p.decoded_queue.extend((1..=6).map(frame));
        let clock = Arc::new(Clock(AtomicI64::new(0)));
        let install = |p: &mut MediaPlayerState| p.schedule_pictures(&frame(0), start, Some(250_000_000), Some(clock.clone()));
        let mut display = install(&mut p);
        assert_eq!(display.take_due(start + Duration::from_millis(150)), Some(frame(2)));
        let due = display.next_due().unwrap();
        for ms in [167, 183, 200] {
            let now = start + Duration::from_millis(ms);
            assert!(due < now);
            assert!(display.take_due(now).is_none());
            assert_eq!(display.next_due(), Some(due), "keep ticking while audio lags");
        }
        clock.0.store(160_000_000, Ordering::Release);
        assert_eq!(display.take_due(start + Duration::from_millis(209)), Some(frame(5)));
        p.retire_schedule();
        p.decoded_queue.clear();
        p.current_time_ns = 0;
        p.decoded_queue.extend((1..=6).map(frame));
        p.seek_generation = 8;
        let mut stale = install(&mut p);
        assert!(stale.active());
        assert!(stale.take_due(start + Duration::from_millis(209)).is_none());
        assert!(p.local_display_delay().is_none());
    }

    #[test]
    fn short_audio_range_and_frozen_mixer_limit_advance() {
        let start = Instant::now();
        let mut p = MediaPlayerState::new(VideoHandle(1), false);
        p.paused = false;
        p.last_audio_pts_ns = Some(0);
        p.decoded_queue.extend((1..=6).map(frame));
        for (end, last) in [(Some(80_000_000), 1), (Some(250_000_000), 2)] {
            p.schedule = None;
            let mut display = p.schedule_pictures(&frame(0), start, end, None);
            let f = display.take_due(start + Duration::from_millis(220)).unwrap();
            assert_eq!(f.frame_id, frame(last).frame_id);
            assert!(!display.active());
        }
        p.retire_schedule();
        assert!(!p.schedule_pictures(&frame(0), start, None, None).active());
    }

    #[test]
    fn pause_during_selection_preserves_the_picture_claimed_by_the_display() {
        let start = Instant::now();
        for displayed_first in [true, false] {
            let mut p = MediaPlayerState::new(VideoHandle(1), false);
            p.paused = false;
            p.current_frame = Some(frame(0));
            p.decoded_queue.extend((1..=6).map(frame));
            let mut display = p.schedule_pictures(&frame(0), start, Some(1_000_000_000), None);
            p.current_time_ns = 130_000_000;
            if !displayed_first { assert_eq!(p.picture_due(), Some(2)); }
            assert_eq!(display.take_due(start + Duration::from_millis(42)), Some(frame(1)));
            if displayed_first { assert_eq!(p.picture_due(), Some(2)); }
            p.paused = true;
            sync_session_playback_state(&mut p);
            assert_eq!(p.current_frame, Some(frame(1)));
            assert_eq!((p.presented_video_frames, p.dropped_video_frames), (1, 0));
            assert_eq!(p.decoded_queue.front(), Some(&frame(2)));
        }
    }

    #[test]
    fn pause_before_next_site_turn_keeps_the_display_picture() {
        let start = Instant::now();
        let mut p = MediaPlayerState::new(VideoHandle(1), false);
        p.paused = false;
        p.current_frame = Some(frame(0));
        p.decoded_queue.extend((1..=6).map(frame));
        let mut display = p.schedule_pictures(&frame(0), start, Some(1_000_000_000), None);
        for moved in [42, 84, 126] {
            display.take_due(start + Duration::from_millis(moved)).unwrap();
        }
        assert_eq!(p.displayed_picture(), Some(&frame(3)));
        p.paused = true;
        sync_session_playback_state(&mut p);
        assert_eq!(p.current_frame, Some(frame(3)));
        assert_eq!((p.presented_video_frames, p.dropped_video_frames), (3, 0));
        assert_eq!(p.current_time_ns, frame(3).pts_ns);
        p.paused = false;
        sync_session_playback_state(&mut p);
        assert_eq!(p.picture_due(), None);
        assert_eq!(p.decoded_queue.front(), Some(&frame(4)));
        assert!(display.take_due(start + Duration::from_millis(200)).is_none());
    }

    #[test]
    fn display_respects_rate_pause_seek_and_discontinuities() {
        let start = Instant::now();
        let mut p = MediaPlayerState::new(VideoHandle(1), false);
        p.paused = false;
        p.playback_rate = 2.;
        p.decoded_queue.extend([frame(1), frame(2), frame(4)]);
        let mut display = p.schedule_pictures(&frame(0), start, Some(1_000_000_000), None);
        assert_eq!(display.next_due(), Some(start + Duration::from_nanos(18_333_333)));
        assert!(display.take_due(start + Duration::from_millis(15)).is_none());
        assert_eq!(display.take_due(start + Duration::from_millis(22)).unwrap().frame_id, 2);
        p.paused = true;
        sync_session_playback_state(&mut p);
        assert_eq!(display.next_due(), None);
        assert!(display.take_due(start + Duration::from_millis(45)).is_none());
        assert_eq!(p.current_time_ns, frame(1).pts_ns);
        assert_eq!(p.current_frame.as_ref(), Some(&frame(1)));
        assert_eq!(p.decoded_queue.front(), Some(&frame(2)));
        p.paused = false;
        let mut display = p.schedule_pictures(&frame(1), start, Some(1_000_000_000), None);
        assert_eq!(display.take_due(start + Duration::from_millis(100)).unwrap().frame_id, 3);
        assert!(!display.active(), "no advance beyond the gap");
        p.retire_schedule();
        p.decoded_queue.push_front(frame(3));
        let mut display = p.schedule_pictures(&frame(2), start, Some(1_000_000_000), None);
        assert!(display.active());
        p.seeking = true;
        sync_session_playback_state(&mut p);
        assert!(display.take_due(start + Duration::from_millis(50)).is_none());
    }
}
