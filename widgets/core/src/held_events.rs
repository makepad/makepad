//! Per-frame events a hidden subtree does not get while it is hidden.
//!
//! A page a `PageFlip` is not showing, and a `View` with `visible: false`,
//! would otherwise walk all their widgets for every frame request of the
//! whole app (a splitter drag sends one on every move). While hidden they
//! only get the frames they're waiting on, unless they set
//! `background_events: true` (a subtree whose frame-driven work must keep
//! running out of sight): whatever was running as the subtree got hidden
//! (a fling, an animation) keeps getting frames until it stops asking, and
//! so does anything that asks for one while handling an event out of sight.
//!
//! Signals, timers and actions still reach hidden subtrees as they happen:
//! they carry the background work (a terminal reading its process's output,
//! a chat receiving streamed tokens, timers, async results, image decodes,
//! the actions an app's hidden pages wait on). The other frame requests are
//! not lost: the ones made while hidden are delivered as one frame event at
//! the subtree's first event after it is shown again.
//!
//! A widget can tell with `in_hidden_subtree` that it's handling actions
//! out of sight, like a menu layer that leaves a menu raised on the bus to
//! a shown layer.

use crate::makepad_platform::*;
use std::collections::{HashSet, VecDeque};

/// The newest frame requests kept while hidden. A widget keeps only its last
/// request, and a hidden widget's chain stops at the request it made as the
/// subtree was hidden, so a long hide only drops requests nobody waits on
/// any more (each widget asking again on every pump).
const MAX_FRAMES: usize = 128;

/// The frame requests hidden subtrees hold, one ring for all of them (a `Cx` global): they
/// hold the same frames, so one copy is kept, and each subtree remembers where its hold
/// began. The first hidden subtree a frame reaches records it; the others find it recorded.
#[derive(Default)]
pub struct HeldFrameRing {
    /// The held requests, oldest first, each once.
    order: VecDeque<NextFrame>,
    /// How many requests were ever held: the newest in `order` is number `pushed - 1`.
    pushed: u64,
    /// The newest request ever held. Ids only grow, so a newer one is held for the first time.
    max_id: u64,
    /// The last frame recorded: its frame and time, its requests (sorted), and the number of
    /// the oldest of them in the ring.
    last_frame: (u64, f64),
    last_ids: Vec<u64>,
    last_from: u64,
    /// The requests of the frame being recorded that are new to the ring.
    fresh: Vec<NextFrame>,
}

impl HeldFrameRing {
    /// Holds the requests of `ne`; the number of the oldest of them, where a hold of it begins.
    fn record(&mut self, ne: &NextFrameEvent) -> u64 {
        if self.last_frame == (ne.frame, ne.time)
            && self.last_ids.len() == ne.set.len()
            && ne.set.iter().all(|frame| self.last_ids.binary_search(&frame.0).is_ok())
        {
            return self.last_from;
        }
        let oldest = self.pushed - self.order.len() as u64;
        let mut from = self.pushed;
        let mut fresh = std::mem::take(&mut self.fresh);
        for &frame in &ne.set {
            let held = if frame.0 > self.max_id { None } else { self.order.iter().position(|held| *held == frame) };
            match held {
                Some(index) => from = from.min(oldest + index as u64),
                None => fresh.push(frame),
            }
        }
        if fresh.len() > MAX_FRAMES {
            fresh.drain(..fresh.len() - MAX_FRAMES);
        }
        for frame in fresh.drain(..) {
            // Drop before the push so the ring never grows past its cap.
            if self.order.len() == MAX_FRAMES {
                self.order.pop_front();
            }
            self.order.push_back(frame);
            self.pushed += 1;
            self.max_id = self.max_id.max(frame.0);
        }
        self.fresh = fresh;
        self.last_frame = (ne.frame, ne.time);
        self.last_ids.clear();
        self.last_ids.extend(ne.set.iter().map(|frame| frame.0));
        self.last_ids.sort_unstable();
        self.last_from = from;
        from
    }

    /// The requests held since number `from` (those still in the ring), as the last frame.
    fn replay(&self, from: u64) -> Option<Event> {
        let oldest = self.pushed - self.order.len() as u64;
        let skip = from.saturating_sub(oldest) as usize;
        let set: HashSet<_> = self.order.iter().skip(skip).copied().collect();
        let (frame, time) = self.last_frame;
        (!set.is_empty()).then(|| Event::NextFrame(NextFrameEvent { frame, time, set }))
    }
}

#[derive(Default)]
pub struct HeldEvents {
    /// Where in the shared ring (`HeldFrameRing`) the frames this subtree holds begin.
    from: Option<u64>,
    /// The hidden subtree is waiting on a frame, so the next one goes through.
    wants_frame: bool,
}

impl HeldEvents {
    /// Whether a hidden subtree skips `event`, keeping the frames for when it's shown. A frame goes
    /// through if `was_shown` (it was shown at its last event) or it asked for one since its last frame.
    pub fn hold(&mut self, cx: &mut Cx, event: &Event, was_shown: bool) -> bool {
        self.hold_in(cx.global::<HeldFrameRing>(), event, was_shown)
    }

    fn hold_in(&mut self, ring: &mut HeldFrameRing, event: &Event, was_shown: bool) -> bool {
        self.wants_frame |= was_shown;
        match event {
            Event::NextFrame(ne) => {
                if std::mem::take(&mut self.wants_frame) {
                    return false;
                }
                let from = ring.record(ne);
                self.from = Some(self.from.map_or(from, |held| held.min(from)));
                true
            }
            event => event.requires_visibility(),
        }
    }

    /// The hidden subtree handled an event, and gets the next frame if it asked for one meanwhile.
    pub fn note_handled(&mut self, asked_for_frame: bool) {
        self.wants_frame |= asked_for_frame;
    }

    pub fn is_empty(&self) -> bool {
        self.from.is_none()
    }

    /// The held frame requests, once, as one frame event.
    pub fn take(&mut self, cx: &mut Cx) -> Option<Event> {
        self.take_from(cx.global::<HeldFrameRing>())
    }

    fn take_from(&mut self, ring: &HeldFrameRing) -> Option<Event> {
        ring.replay(self.from.take()?)
    }
}

/// How many hidden subtrees the event being handled is inside of.
#[derive(Default)]
struct HiddenDepth(usize);

/// Hands actions to a hidden subtree, so everything in it sees `in_hidden_subtree`.
pub(crate) fn handle_in_hidden_subtree(cx: &mut Cx, handle: impl FnOnce(&mut Cx)) {
    cx.global::<HiddenDepth>().0 += 1;
    // Caught and passed on, so a panic contained further up doesn't leave the rest of the app "hidden".
    let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handle(cx)));
    cx.global::<HiddenDepth>().0 -= 1;
    if let Err(panic) = out {
        std::panic::resume_unwind(panic);
    }
}

/// Whether the actions being handled are going through a hidden subtree.
pub fn in_hidden_subtree(cx: &Cx) -> bool {
    cx.get_global_ref::<HiddenDepth>().is_some_and(|depth| depth.0 > 0)
}

#[cfg(test)]
mod tests {
    use crate::{makepad_draw::*, page_flip::PageFlip, view::View, widget::*};
    use std::{cell::RefCell, rc::Rc};

    type Log = Rc<RefCell<Vec<String>>>;

    /// Writes down every event that reaches it.
    struct Probe {
        uid: WidgetUid,
        log: Log,
    }

    impl ScriptApply for Probe {}

    impl WidgetNode for Probe {
        fn widget_uid(&self) -> WidgetUid { self.uid }
        fn walk(&mut self, _cx: &mut Cx) -> Walk { Walk::default() }
        fn area(&self) -> Area { Area::Empty }
        fn redraw(&mut self, _cx: &mut Cx) {}
    }

    impl Widget for Probe {
        fn handle_event(&mut self, _cx: &mut Cx, event: &Event, _scope: &mut Scope) {
            let seen = match event {
                Event::NextFrame(ne) => {
                    let mut ids: Vec<u64> = ne.set.iter().map(|frame| frame.0).collect();
                    ids.sort();
                    format!("frame{ids:?}")
                }
                Event::Timer(te) => format!("timer{}", te.timer_id),
                Event::Signal => "signal".into(),
                Event::Actions(_) => "actions".into(),
                _ => return,
            };
            self.log.borrow_mut().push(seen);
        }
    }

    fn probe_in(widget: &WidgetRef) -> Log {
        let log = Log::default();
        let probe = WidgetRef::new_with_inner(Box::new(Probe { uid: WidgetUid::new(), log: log.clone() }));
        widget.borrow_mut::<View>().unwrap().children.push((live_id!(probe), probe));
        log
    }

    fn frame(ids: &[u64]) -> Event {
        Event::NextFrame(NextFrameEvent { frame: 1, time: 0.0, set: ids.iter().map(|id| NextFrame(*id)).collect() })
    }

    fn timer(id: u64) -> Event {
        Event::Timer(TimerEvent { time: None, timer_id: id })
    }

    /// Frame requests, timers (one twice), a signal and actions.
    fn background(cx: &mut Cx, widget: &mut dyn Widget) {
        for event in [frame(&[5]), timer(7), timer(7), timer(9), Event::Signal, Event::Actions(Vec::new()), frame(&[6])] {
            widget.handle_event(cx, &event, &mut Scope::empty());
        }
    }

    const EVERYTHING: [&str; 7] = ["frame[5]", "timer7", "timer7", "timer9", "signal", "actions", "frame[6]"];
    /// What a hidden subtree gets as it happens: the background work.
    const LIVE: [&str; 5] = ["timer7", "timer7", "timer9", "signal", "actions"];
    const REPLAY: [&str; 1] = ["frame[5, 6]"];

    #[test]
    fn a_hidden_page_gets_what_it_missed_once_when_shown() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        let mut pages = cx.with_vm(|vm| {
            crate::script_mod(vm);
            let value = crate::script_eval!(vm, {use mod.widgets.* PageFlip{
                active_page: @one
                one := View{}
                two := View{}
                three := View{background_events: true}
            }});
            PageFlip::script_from_value(vm, value)
        });
        let [one, two, three] = [live_id!(one), live_id!(two), live_id!(three)].map(|id| pages.page(&mut cx, id).unwrap());
        let (one, two, three) = (probe_in(&one), probe_in(&two), probe_in(&three));

        background(&mut cx, &mut pages);
        assert_eq!(*one.borrow(), EVERYTHING, "the shown page gets every event");
        assert_eq!(*two.borrow(), LIVE, "a page out of sight gets its timers, signals and actions, not frames");
        two.borrow_mut().clear();
        assert_eq!(*three.borrow(), EVERYTHING, "a background_events page keeps getting them");

        pages.set_active_page(&mut cx, live_id!(two)).unwrap();
        one.borrow_mut().clear();
        three.borrow_mut().clear();
        pages.handle_event(&mut cx, &timer(11), &mut Scope::empty());
        let mut expected: Vec<&str> = REPLAY.to_vec();
        expected.push("timer11");
        assert_eq!(*two.borrow(), expected, "shown again: one frame with every request made meanwhile, then the event");
        assert_eq!(*one.borrow(), ["timer11"], "the page now hidden still gets timers");
        assert_eq!(*three.borrow(), ["timer11"]);

        two.borrow_mut().clear();
        pages.handle_event(&mut cx, &frame(&[8]), &mut Scope::empty());
        assert_eq!(*two.borrow(), ["frame[8]"], "the replay happens once");
    }

    #[test]
    fn a_hidden_view_gets_what_it_missed_once_when_shown() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        let (hidden, kept) = cx.with_vm(|vm| {
            crate::script_mod(vm);
            let hidden = crate::script_eval!(vm, {use mod.widgets.* View{visible: false}});
            let kept = crate::script_eval!(vm, {use mod.widgets.* View{visible: false background_events: true}});
            (WidgetRef::script_from_value(vm, hidden), WidgetRef::script_from_value(vm, kept))
        });
        let (hidden_log, kept_log) = (probe_in(&hidden), probe_in(&kept));

        background(&mut cx, &mut *hidden.borrow_mut::<View>().unwrap());
        background(&mut cx, &mut *kept.borrow_mut::<View>().unwrap());
        assert_eq!(*hidden_log.borrow(), LIVE, "a hidden view gets its timers, signals and actions, not frames");
        hidden_log.borrow_mut().clear();
        assert_eq!(*kept_log.borrow(), EVERYTHING, "a hidden background_events view keeps getting them");

        hidden.set_visible(&mut cx, true);
        hidden.handle_event(&mut cx, &timer(11), &mut Scope::empty());
        let mut expected: Vec<&str> = REPLAY.to_vec();
        expected.push("timer11");
        assert_eq!(*hidden_log.borrow(), expected);
        hidden_log.borrow_mut().clear();
        hidden.handle_event(&mut cx, &frame(&[8]), &mut Scope::empty());
        assert_eq!(*hidden_log.borrow(), ["frame[8]"], "the replay happens once");
    }

    #[test]
    fn held_events_caps_ring_at_max_frames_without_unbounded_growth() {
        use super::{HeldEvents, HeldFrameRing, MAX_FRAMES};
        fn hold(held: &mut HeldEvents, ring: &mut HeldFrameRing, frame: u64, ids: &[u64]) {
            let set = ids.iter().map(|id| NextFrame(*id)).collect();
            let event = Event::NextFrame(NextFrameEvent { frame, time: frame as f64, set });
            assert!(held.hold_in(ring, &event, false), "a hidden subtree holds the frames it didn't ask for");
        }
        let max = MAX_FRAMES as u64;
        let (mut held, mut ring) = (HeldEvents::default(), HeldFrameRing::default());
        // A long hide: shown widgets ask for a new frame on every pump, one of them again and again.
        for frame in 0..max {
            hold(&mut held, &mut ring, frame, &[frame, 0]);
        }
        assert_eq!(ring.order.len(), MAX_FRAMES, "a request asked for again is held once");
        let capacity = ring.order.capacity();
        for frame in max..10 * max {
            hold(&mut held, &mut ring, frame, &[frame]);
        }
        hold(&mut held, &mut ring, 10 * max, &[10 * max - 1]);
        assert_eq!(ring.order.len(), MAX_FRAMES);
        assert_eq!(ring.order.capacity(), capacity, "the ring never grows past its size");

        let Some(Event::NextFrame(replay)) = held.take_from(&ring) else { panic!("the held frames replay") };
        assert_eq!((replay.frame, replay.time), (10 * max, (10 * max) as f64), "as the last frame held");
        let mut ids: Vec<u64> = replay.set.iter().map(|frame| frame.0).collect();
        ids.sort();
        assert_eq!(ids, (9 * max..10 * max).collect::<Vec<_>>(), "the newest requests, the oldest dropped");
        assert!(held.is_empty() && held.take_from(&ring).is_none(), "the replay happens once");

        // A batch containing both the oldest held frame and a new one must still keep `1..=max`
        // regardless of HashSet iteration order.
        for seed in 0..16u64 {
            let (mut held, mut ring) = (HeldEvents::default(), HeldFrameRing::default());
            for frame in 0..max {
                hold(&mut held, &mut ring, frame, &[frame]);
            }
            hold(&mut held, &mut ring, max + seed, &[0, max]);
            let Some(Event::NextFrame(batch_replay)) = held.take_from(&ring) else { panic!("batch replay") };
            let mut batch_ids: Vec<u64> = batch_replay.set.iter().map(|f| f.0).collect();
            batch_ids.sort();
            assert_eq!(batch_ids, (1..=max).collect::<Vec<_>>());
        }
    }

    #[test]
    fn hidden_views_share_one_ring_and_each_replays_what_it_missed() {
        use super::{HeldFrameRing, MAX_FRAMES};
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        let views: Vec<WidgetRef> = cx.with_vm(|vm| {
            crate::script_mod(vm);
            (0..64).map(|_| {
                let value = crate::script_eval!(vm, {use mod.widgets.* View{visible: false}});
                WidgetRef::script_from_value(vm, value)
            }).collect()
        });
        let logs: Vec<Log> = views.iter().map(probe_in).collect();
        let max = MAX_FRAMES as u64;
        let send = |cx: &mut Cx, views: &[WidgetRef], id: u64| {
            let event = Event::NextFrame(NextFrameEvent { frame: id, time: id as f64, set: [NextFrame(id)].into_iter().collect() });
            for view in views {
                view.handle_event(cx, &event, &mut Scope::empty());
            }
        };
        // The last view is hidden 10 frames before the others are shown again.
        for id in 1..=3 * max {
            let hidden = if id <= 3 * max - 10 { &views[..63] } else { &views[..] };
            send(&mut cx, hidden, id);
            assert_eq!(cx.global::<HeldFrameRing>().pushed, id, "each frame is recorded once, however many views hold it");
        }
        assert!(logs.iter().all(|log| log.borrow().is_empty()), "hidden views get no frames");

        for view in &views {
            view.set_visible(&mut cx, true);
            view.handle_event(&mut cx, &timer(1), &mut Scope::empty());
        }
        let newest = format!("frame{:?}", (2 * max + 1..=3 * max).collect::<Vec<_>>());
        for log in &logs[..63] {
            assert_eq!(*log.borrow(), [newest.as_str(), "timer1"], "each replays the newest frames, once");
        }
        let late = format!("frame{:?}", (3 * max - 9..=3 * max).collect::<Vec<_>>());
        assert_eq!(*logs[63].borrow(), [late.as_str(), "timer1"], "a view hidden later replays only what it missed");
    }
}
