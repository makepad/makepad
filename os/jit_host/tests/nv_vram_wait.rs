//! VRAM refused to a session while its own frees are on their way back, without a GPU.
#[path = "../src/hal_nv/vram_wait.rs"]
mod vram_wait;

use vram_wait::VramWait;

/// A card of `room` bytes whose worker answers allocations and frees in order.
fn resize(room: i64, jobs: &[(char, i64)]) -> Vec<i64> {
    let (mut free, mut wait, mut made) = (room, VramWait::default(), Vec::new());
    let mut queue: std::collections::VecDeque<_> = jobs.iter().copied().collect();
    for (kind, _) in jobs {
        if *kind == 'f' { wait.freeing(); }
    }
    while let Some((kind, bytes)) = queue.pop_front() {
        match kind {
            'f' => {
                free += bytes;
                queue.extend(wait.freed().into_iter().map(|bytes| ('a', bytes)));
            }
            _ if bytes <= free => { free -= bytes; made.push(bytes); }
            _ => if !wait.refused(bytes) { made.push(-bytes); },
        }
    }
    made
}

#[test]
fn a_refused_allocation_waits_for_the_frees_on_their_way() {
    // the new size is asked for before the old one is freed, and fits only after it
    assert_eq!(resize(40, &[('a', 32), ('a', 32), ('f', 32), ('f', 32)]), [32, 32]);
    // it may take more than one free
    assert_eq!(resize(0, &[('a', 64), ('f', 32), ('f', 32)]), [64]);
}

#[test]
fn it_fails_once_no_free_is_left_to_wait_for() {
    assert_eq!(resize(0, &[('a', 64), ('f', 32)]), [-64]);
    // and at once when nothing was being freed
    assert_eq!(resize(16, &[('a', 32)]), [-32]);
}

#[test]
fn what_failed_is_asked_again_at_a_later_free() {
    let mut wait = VramWait::default();
    // the old surface's free is still queued behind a frame when the new one is refused
    assert!(!wait.refused(32), "nothing to wait for: the frame goes on without it");
    wait.freeing();
    assert_eq!(wait.freed(), [32]);
    assert!(wait.freed().is_empty(), "each refusal is asked again once");
}
