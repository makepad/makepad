//! A child's window between the session that draws it and the one that samples it, without a GPU.
#[path = "../src/hal_nv/window_use.rs"]
mod window_use;

use window_use::WindowUse;

const PARENT: u64 = 7;
const OTHER: u64 = 9;

#[test]
fn a_child_draws_again_only_once_every_reading_frame_completed() {
    let mut window = WindowUse::default();
    assert!(window.reads_done(|_| unreachable!("no reader to ask")));
    // the parent's frame is being handed over: whatever its channel did, it still reads
    window.read(PARENT, None);
    assert!(!window.reads_done(|_| Some((u64::MAX - 1, false))));
    window.read(PARENT, Some(10));
    window.read(OTHER, Some(4));
    let mut done = [(PARENT, 9), (OTHER, 4)];
    let poll = |done: &[(u64, u64)], owner| done.iter().find(|d| d.0 == owner).map(|d| (d.1, false));
    assert!(!window.reads_done(|owner| poll(&done, owner)));
    done[0].1 = 10;
    assert!(window.reads_done(|owner| poll(&done, owner)));
    // a newer frame of the same reader stands for its earlier ones
    window.read(PARENT, Some(12));
    window.read(PARENT, None);
    assert!(!window.reads_done(|_| Some((12, false))));
}

#[test]
fn a_reader_that_is_gone_or_stopped_holds_nothing() {
    let mut window = WindowUse::default();
    window.read(PARENT, None);
    window.read(OTHER, Some(100));
    assert!(window.reads_done(|owner| if owner == PARENT { None } else { Some((3, true)) }));
    // and is forgotten: it is not asked again
    assert!(window.reads_done(|_| unreachable!("forgotten readers")));
}

#[test]
fn its_own_frame_keeps_readers_off_until_handed_over() {
    let mut window = WindowUse::default();
    assert!(!window.drawing());
    window.draw();
    assert!(window.drawing());
    window.drawn();
    assert!(!window.drawing());
}

#[test]
fn host_copies_pin_one_slot_until_the_last_worker_finishes() {
    let mut slot = WindowUse::default();
    slot.draw();
    assert!(slot.capture().is_none());
    slot.drawn();
    let first = slot.capture().unwrap();
    let second = slot.capture().unwrap();
    drop(first);
    assert!(slot.capturing());
    assert!(!WindowUse::default().capturing());
    drop(second);
    assert!(!slot.capturing());
}
