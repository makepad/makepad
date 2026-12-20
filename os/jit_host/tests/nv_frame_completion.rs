//! Exercise the NVIDIA session's completion queue without a GPU or a JIT image.
#[path = "../src/hal_nv/frame_completion.rs"]
mod frame_completion;

use frame_completion::{FrameCompletions, ScreenHandoff};
use makepad_hal::{session::{WindowObj, World, HOST}, window_kind, window_style, Id};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

fn wake(order: &Arc<Mutex<Vec<usize>>>, id: usize) -> Arc<dyn Fn() + Send + Sync> {
    let order = order.clone();
    Arc::new(move || order.lock().unwrap().push(id))
}

#[test]
fn each_marker_waits_for_its_submission_and_fence_in_session_order() {
    let mut replies = FrameCompletions::default();
    let order = Arc::default();
    let mut first = replies.request(wake(&order, 1));
    let mut second = replies.request(wake(&order, 2));
    let mut third = replies.request(wake(&order, 3));
    replies.resolve(6);
    assert!(first.poll().is_none());
    replies.submitted(7);
    replies.submitted(7);
    assert!(replies.awaiting_fence());
    replies.resolve(6);
    assert!(order.lock().unwrap().is_empty());
    replies.resolve(7);
    assert!(matches!(first.poll(), Some(Ok(None))));
    assert!(matches!(second.poll(), Some(Ok(None))));
    assert!(third.poll().is_none());
    assert!(!replies.awaiting_fence());
    replies.submitted(9);
    replies.resolve(8);
    assert!(third.poll().is_none());
    replies.resolve(10);
    replies.resolve(11);
    assert!(matches!(third.poll(), Some(Ok(None))));
    assert_eq!(*order.lock().unwrap(), [1, 2, 3]);
}

#[test]
fn closing_or_faulting_fails_queued_and_submitted_readers_once() {
    let mut replies = FrameCompletions::default();
    let order = Arc::default();
    let submitted = replies.request(wake(&order, 1));
    replies.submitted(4);
    let queued = replies.request(wake(&order, 2));
    replies.fail("channel failed");
    replies.resolve(4);
    replies.fail("session closed");
    assert!(!replies.awaiting_fence());
    for mut completion in [submitted, queued] {
        assert!(matches!(completion.poll(), Some(Err(e)) if e == "channel failed"));
    }
    assert_eq!(*order.lock().unwrap(), [1, 2]);
}

#[test]
fn firmware_splash_reserves_the_first_frame_for_the_resident_desktop() {
    let mut world = World::new();
    let wm = world.open_session(0, 0, true, 1.0);
    let child = world.open_session(0, wm, true, 1.0);
    let app = world.open(0);
    let boot = AtomicU32::new(0);
    let armed = AtomicBool::new(true);
    for sid in [HOST, child, app] {
        assert_eq!(ScreenHandoff::candidate(world.session(sid).unwrap(), 0, true, false), None);
    }
    let s = world.session_mut(wm).unwrap();
    assert_eq!(ScreenHandoff::candidate(s, 0, false, false), None);
    assert_eq!(ScreenHandoff::candidate(s, 0, true, true), None);
    s.closing = true;
    assert_eq!(ScreenHandoff::candidate(s, 0, true, false), None);
    s.closing = false;
    let handoff = ScreenHandoff::candidate(s, boot.load(Ordering::Acquire), true, false).unwrap();
    assert_eq!(handoff, ScreenHandoff::Desktop);
    let mode = (800, 600);
    let main = Id::new(1, 1);
    assert!(!handoff.matches(s, main, mode, mode));
    for (i, kind, parent, eligible) in [
        (1, window_kind::NORMAL | window_style::EXACT_SIZE, Id::NONE, true),
        (2, window_kind::CHROMELESS, Id::NONE, true),
        (3, window_kind::POPUP, Id::NONE, false),
        (4, window_kind::NORMAL, main, false),
    ] {
        let id = Id::new(i, 1);
        s.windows.insert(wm, id, wm, WindowObj { kind, parent, ..WindowObj::default() }).unwrap();
        assert_eq!(handoff.matches(s, id, mode, mode), eligible);
    }
    assert!(!handoff.matches(s, main, (799, 600), mode));
    assert!(!handoff.matches(s, main, (800, 599), mode));
    assert_eq!(handoff.finish(&boot, &armed), Some(0));
    assert_eq!(handoff.finish(&boot, &armed), None);
}

#[test]
fn hal_splash_attaches_without_consuming_the_successors_notification() {
    let mut world = World::new();
    let splash = world.open(0);
    let app = world.open(0);
    let boot = AtomicU32::new(splash);
    let armed = AtomicBool::new(true);
    let role = |sid, occupied| ScreenHandoff::candidate(world.session(sid).unwrap(), splash, false, occupied);
    assert_eq!(role(splash, false), Some(ScreenHandoff::Splash));
    assert_eq!(role(splash, true), None);
    assert_eq!(role(splash, false).unwrap().finish(&boot, &armed), None);
    assert!(armed.load(Ordering::Acquire));
    let transfer = role(app, true).unwrap();
    assert_eq!(transfer, ScreenHandoff::Application(splash));
    assert_eq!(role(app, false), Some(transfer));
    assert_eq!(transfer.finish(&boot, &armed), Some(splash));
    assert_eq!(boot.load(Ordering::Acquire), 0);
    assert_eq!(transfer.finish(&boot, &armed), None);
}

#[test]
fn a_shown_window_keeps_asking_for_the_display_until_it_can_have_it() {
    let mut world = World::new();
    let wm = world.open_session(0, 0, true, 1.0);
    let s = world.session_mut(wm).unwrap();
    let (first, second, small) = (Id::new(1, 1), Id::new(2, 1), Id::new(3, 1));
    for id in [first, second, small] {
        s.windows.insert(wm, id, wm, WindowObj { kind: window_kind::NORMAL, ..WindowObj::default() }).unwrap();
    }
    let mode = (2560, 1440);
    let shown = [(small, (800, 600)), (first, mode), (second, mode)];
    let asking = |before| ScreenHandoff::Desktop.asking(s, mode, before, shown.into_iter());
    // no earlier request is needed: its frames may all have completed while the output changed
    assert_eq!(asking(None), Some(first));
    assert_eq!(asking(Some(second)), Some(second));
    assert_eq!(asking(Some(small)), Some(first));
    assert_eq!(ScreenHandoff::Desktop.asking(s, (1920, 1080), Some(first), shown.into_iter()), None);
}
