// SPDX-License-Identifier: MIT OR Apache-2.0
use super::*;
use super::tests::{draw, queue_frame, settle, virtual_display};
use crate::backend::tests::{core, guest_device, TestCore, CLOCK};
use crate::mock::Peer;
use device::gpu_exec::AgxGpuContext;
use makepad_os_agx_isa::gpu_exec::{GpuContext, Placement};

/// A desktop on a virtual screen, over a GPU that can boot again.
fn desktop(peer: &Peer) -> TestCore {
    peer.0.lock().unwrap().restarts = true;
    let mut core = core(peer, []);
    core.display_command(7, 1, virtual_display("128x64@60", "off"));
    settle(&mut core);
    core.done.clear();
    core
}

/// Queues a pass and its end for app session `sid`.
fn queue_app(core: &mut TestCore, sid: u32) {
    let target = core.display;
    let mut pass = pass::fill(&mut core.device, &target, Apple9Background::Clear([0.; 4])).unwrap();
    pass.window = false;
    core.commands.push(false, Command::Pass(sid, pass));
}

#[test]
fn a_failure_in_either_slot_ends_both_frames_and_the_next_ones_draw() {
    let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
    for failed in [0, 1] {
        for fault in [None, Some(2)] {
            let mut peer = Peer::new();
            let mut core = desktop(&peer);
            for n in 1..=2 { queue_frame(&mut core, n); }
            settle(&mut core);
            assert_eq!(peer.kicks(), 2);
            if failed == 1 { peer.retire(1); settle(&mut core); }
            let (front, screen) = (core.front, core.drawn().to_vec());
            let (capture, reply) = CompletionReply::unrung();
            core.finishing.push_back(Finishing::Completion { stamp: core.device.last_stamp(), reply });

            peer.time_out(fault);
            settle(&mut core);
            assert_eq!(core.fault.as_deref().map(|e| e.contains("GpuFault")), Some(fault.is_some()), "{:?}", core.fault);
            let suspect = core.device.suspect().expect("a pass was in flight");
            assert_eq!((suspect.session, suspect.slot, suspect.in_flight), (7, failed, 2 - failed));
            assert!(matches!(core.done.last(), Some(Done::DeviceLost)));
            assert_eq!((core.finishing.len(), core.held_buffers().count(), core.acquired), (0, 0, None));
            for (reply, result) in std::mem::take(&mut core.replies) { reply.send(result); }
            assert!(capture.poll().is_some_and(|a| a.is_err()), "the capture hears of it");

            // More trouble changes nothing, and a processor that will not sleep keeps its memory.
            core.lose("again".into());
            assert_eq!(core.done.iter().filter(|d| matches!(d, Done::DeviceLost)).count(), 1);
            let live = peer.live_pages();
            peer.0.lock().unwrap().restless = true;
            assert!(core.restart().is_err() && core.fault.is_some());
            assert_eq!(peer.live_pages(), live);
            peer.0.lock().unwrap().restless = false;

            core.restart().unwrap();
            core.done.clear();
            assert_eq!((core.drawn(), core.front), (&screen[..], front), "the last picture stays");
            assert!(screen.iter().chain(&core.buffers).all(|fb| peer.mapped(fb.gpu_va)));
            for n in 3..=6 {
                draw(&mut core, &mut peer, n);
                assert_eq!(SCANOUT.try_read().unwrap().surface.frame, n);
            }
            core.before_exit();
            assert_eq!(peer.live_pages(), 0, "a restart leaks nothing");
        }
    }
}

#[test]
fn a_silent_hang_is_noticed_and_a_board_that_cannot_restart_stays_lost() {
    let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
    let peer = Peer::new();
    let mut core = desktop(&peer);
    peer.0.lock().unwrap().restarts = false;
    queue_frame(&mut core, 1);
    settle(&mut core);
    settle(&mut core);
    assert!(core.fault.is_none());
    core.device.stall_ns = 0;
    settle(&mut core);
    assert_eq!(core.fault.as_deref(), Some("AGX: GpuTimeout"));
    assert!(core.restart().is_err() && core.fault.is_some());
    settle(&mut core);
    assert_eq!(core.scanout.lost, 1, "the display hands the machine to its watchdog once");
    core.before_exit();
    assert_eq!(peer.live_pages(), 0);
}

#[test]
fn a_pass_past_its_stamp_is_polled_until_the_firmware_lets_go() {
    let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut peer = Peer::new();
    let mut core = desktop(&peer);
    queue_frame(&mut core, 1);
    settle(&mut core);
    assert!(!core.device.needs_poll(), "the interrupt announces the end");
    for stage in [0, 1] { peer.retire_lane(1, stage); }
    settle(&mut core);
    assert!(core.device.needs_poll() && core.done.is_empty());
    peer.notify(1);
    settle(&mut core);
    assert!(!core.device.needs_poll());
    assert!(matches!(core.done[..], [Done::Frame { frame: 1, presented: Some(_), .. }]));
    core.before_exit();
}

#[test]
fn a_session_that_keeps_stopping_the_gpu_is_refused_and_the_desktop_never() {
    let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut peer = Peer::new();
    let mut core = desktop(&peer);
    core.active_session = Some(7);
    for sid in [9, 7] {
        for n in 1..=MAX_STRIKES + 1 {
            assert_eq!(core.barred(sid), sid == 9 && n > MAX_STRIKES, "session {sid} after {} failures", n - 1);
            queue_app(&mut core, sid);
            settle(&mut core);
            peer.time_out(None);
            settle(&mut core);
            assert_eq!(core.device.suspect().map(|s| s.session), Some(sid));
            assert_eq!(core.scanout.lost, 0, "a GPU that starts again is not lost");
            core.restart().unwrap();
        }
    }
    // Another VM's fault is no pass's.
    queue_app(&mut core, 10);
    settle(&mut core);
    peer.time_out(Some(8));
    settle(&mut core);
    assert!(core.fault.is_some() && core.device.suspect().is_none() && !core.strikes.contains_key(&10));
    core.restart().unwrap();
    // Failures far apart do not add up, and a closed session's are forgotten.
    let far = STRIKE_WINDOW_NS * 2;
    for n in 1..=u64::from(MAX_STRIKES) { core.strike(11, n * far); }
    assert!(!core.barred(11));
    core.session_closed(9);
    assert!(!core.barred(9));
    core.before_exit();
}

#[test]
fn a_guest_of_the_last_boot_frees_its_own_and_touches_nothing_of_the_next() {
    let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut peer = Peer::new();
    let shared = guest_device(&peer);
    peer.0.lock().unwrap().restarts = true;
    let baseline = peer.live_pages();
    let open = || AgxGpuContext::open(Some(shared.clone()), 16 << 20, Arc::default()).unwrap();
    let mut old = open();
    old.alloc(64, 4, Placement::HostVisible).unwrap();
    peer.time_out(Some(8));
    {
        let mut core = shared.core();
        while core.service() {}
        assert!(core.fault.is_some());
        core.restart().unwrap();
    }
    // The next guest gets the queue and the address spaces the old one had.
    let mut new = open();
    let mem = new.alloc(64, 4, Placement::HostVisible).unwrap();
    new.write_host(mem.id, 0, &[5; 64]).unwrap();
    assert!(old.alloc(64, 4, Placement::HostVisible).is_err());
    let closed = Box::new(old).destroy();
    assert!(closed.reclaimed_bytes > 0);
    assert_eq!(closed.quarantined_bytes, 0);
    let mut bytes = [0; 64];
    new.read_host(mem.id, 0, &mut bytes).unwrap();
    assert_eq!(bytes, [5; 64]);
    assert_eq!(Box::new(new).destroy().quarantined_bytes, 0);
    assert_eq!(peer.live_pages(), baseline);
    shared.core().before_exit();
    assert_eq!(peer.live_pages(), 0);
}
