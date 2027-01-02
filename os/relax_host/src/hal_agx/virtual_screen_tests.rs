// SPDX-License-Identifier: MIT OR Apache-2.0
use super::*;
use crate::backend::tests::{answers, core, fb, mode, window, TestCore, CLOCK};
use crate::mock::Peer;
use makepad_hal::direct::{DisplayCommand, DisplayInventory, VIRTUAL_OUTPUT};

impl Peer {
    /// Contiguous allocations not given back.
    fn contiguous(&self) -> usize { self.0.lock().unwrap().contiguous.len() }
    fn limit_contiguous(&self, bytes: Option<u64>) { self.0.lock().unwrap().contiguous_limit = bytes; }
}

pub(super) fn virtual_display(mode: &str, panels: &str) -> DisplayCommand {
    DisplayCommand::Virtual(Some(VirtualDisplay::parse(mode, panels).unwrap()))
}

fn virtual_mode(text: &str) -> DisplayCommand {
    DisplayCommand::Mode { name: VIRTUAL_OUTPUT.into(), mode: Some(text.into()) }
}

/// Queues the window frame `n` of the desktop, session 7.
pub(super) fn queue_frame(core: &mut TestCore, n: u64) {
    core.active_session = Some(7);
    let target = core.display;
    let pass = pass::fill(&mut core.device, &target, Apple9Background::Clear([0.; 4])).unwrap();
    core.commands.push(true, Command::Pass(7, pass));
    core.commands.push(true, Command::Finish { sid: 7, target: window(), kind: target::WINDOW, frame: n, queued_ns: 0, cancelled: false });
}

/// Turns until nothing more can go: one turn stops after a while to let retirement in.
pub(super) fn settle(core: &mut TestCore) { while core.service() {} }

/// Draws frame `n` to its end. The GPU has retired nothing after it.
pub(super) fn draw(core: &mut TestCore, peer: &mut Peer, n: u64) {
    queue_frame(core, n);
    core.service();
    peer.retire(peer.kicks());
    core.service();
    assert!(core.done.iter().any(|d| matches!(d, Done::Frame { frame, presented: Some(_), .. } if *frame == n)), "frame {n} was not presented");
    core.done.clear();
}

/// The GPU ends the monitor's copy that is in flight.
fn finish_copy(core: &mut TestCore, peer: &mut Peer) {
    assert!(core.finishing.iter().any(|f| matches!(f, Finishing::Monitor { .. })));
    peer.retire(peer.kicks());
    core.service();
}

fn newest() -> AgxPresentedSurface { SCANOUT.try_read().expect("a frame to encode").surface }

/// The size submission `n` renders.
fn render_size(peer: &Peer, n: u32) -> (u64, u64) {
    let size = peer.fragment_quad(n, 0x9c8);
    (size & 0xffff_ffff, size >> 32)
}

#[test]
fn the_desktop_moves_to_a_screen_of_its_own_with_the_panels_off_and_back() {
    let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut peer = Peer::new();
    let mut core = core(&peer, []);
    let display = core.buffers.clone();
    core.scanout.free.extend([0, 1]);
    draw(&mut core, &mut peer, 1);
    assert_eq!((&core.scanout.presented[..], newest().phys_addr), (&[0][..], display[0].pa));

    // 130 pixels fit the encoder's step at 128. Frames recorded for the old size go.
    queue_frame(&mut core, 2);
    core.display_command(7, 50, virtual_display("130x97@120", "off"));
    core.service();
    assert_eq!(answers(&mut core), [(7, 50, None)]);
    assert_eq!((core.display.width(), core.display.height(), core.display.stride_bytes()), (128, 96, 512));
    let screen = core.drawn().to_vec();
    assert_eq!(screen.len(), SCREEN_BUFFERS);
    for (i, buffer) in screen.iter().enumerate() {
        assert_eq!(buffer.pa, screen[0].pa + i as u64 * 512 * 96, "one contiguous block");
        assert!((buffer.gpu_va..buffer.gpu_va + buffer.bytes()).step_by(UAT_PAGE_SIZE as usize).all(|va| peer.mapped(va)));
    }

    // The windows and the pointer hear of the drawn size, the WM of the screen and its clock.
    assert_eq!(display_period_ns(), 1_000_000_000_000 / 120_000);
    let geom = core.take_os_geom().expect("the window is told");
    assert_eq!((geom.display, geom.changed), ((128, 96), true));
    let (generation, inventory) = geom.inventory.unwrap();
    let read = DisplayInventory::read(&inventory).unwrap().snapshot;
    assert_eq!(generation, 4);
    assert_eq!(read.outputs.iter().map(|o| (o.name.as_str(), o.width, o.height, o.refresh_hz)).collect::<Vec<_>>(),
        [(VIRTUAL_OUTPUT, 130, 97, 120.0), (DISPLAY_OUTPUT, 1920, 1080, 60.0)]);
    let [shown] = &read.screens[..] else { panic!("one screen") };
    assert_eq!((shown.name.as_str(), shown.width, shown.height), (VIRTUAL_OUTPUT, 128, 96));
    assert_eq!((read.paced_by.as_deref(), read.virtual_display), (Some(VIRTUAL_OUTPUT), core.wanted_screen()));

    // The monitor gets one black picture, then nothing.
    assert_eq!(render_size(&peer, peer.kicks()), (64, 64));
    finish_copy(&mut core, &mut peer);
    assert_eq!(core.scanout.presented, [0, 1]);
    assert!(matches!(core.done[..], [Done::Frame { frame: 2, presented: None, .. }]));
    core.done.clear();
    core.scanout.free.extend([0, 1]);

    // Each frame is the encoder's next source, and never drawn over while it is read.
    draw(&mut core, &mut peer, 3);
    let read = SCANOUT.try_read().unwrap();
    let AgxPresentedSurface { width, height, stride_bytes, frame, phys_addr, .. } = read.surface;
    assert_eq!((width, height, stride_bytes, frame), (128, 96, 512, 3));
    assert!(screen.iter().any(|buffer| buffer.pa == phys_addr));
    for n in 4..9 {
        draw(&mut core, &mut peer, n);
        assert_ne!(core.drawn()[core.front.unwrap()].pa, phys_addr, "frame {n} drew what the encoder reads");
    }
    assert_eq!((core.scanout.free.len(), core.scanout.presented.len(), core.finishing.len()), (2, 2, 0));

    // Back: the display's buffers and clock at once, the screen's memory after the encoder.
    core.display_command(7, 51, DisplayCommand::Virtual(None));
    core.service();
    assert_eq!(answers(&mut core), [(7, 51, None)]);
    assert_eq!((core.drawn(), core.display.width(), display_period_ns()), (&display[..], 64, 16_666_666));
    core.service();
    assert_eq!(peer.contiguous(), 1, "the encoder still reads it");
    drop(read);
    core.service();
    assert_eq!((peer.contiguous(), core.retired_screens.len()), (0, 0));
    assert!(!screen.iter().any(|buffer| peer.mapped(buffer.gpu_va)));
    assert!(SCANOUT.try_read().is_none(), "no freed frame is left to encode");
    let (generation, inventory) = core.take_os_geom().unwrap().inventory.unwrap();
    let read = DisplayInventory::read(&inventory).unwrap().snapshot;
    assert_eq!((generation, read.virtual_display, read.paced_by, read.screens[0].name.as_str()), (5, None, None, DISPLAY_OUTPUT));
    draw(&mut core, &mut peer, 10);
    assert_eq!((&core.scanout.presented[..], newest().phys_addr), (&[0, 1, 0][..], display[0].pa));
    assert!(core.fault.is_none());
    core.before_exit();
    assert_eq!(peer.live_pages(), 0);
}

#[test]
fn a_mirroring_monitor_gets_the_newest_frame_when_it_can_and_never_holds_the_desktop() {
    let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut peer = Peer::new();
    let mut core = core(&peer, [Ok(AgxModeChange::Applied)]);
    core.display_command(7, 60, virtual_display("128x64@60", "mirror"));
    core.service();
    assert_eq!(answers(&mut core), [(7, 60, None)]);
    assert!(core.monitor_owed.is_none(), "nothing to show yet");

    // A monitor without a free buffer: the desktop goes on.
    for n in 1..6 { draw(&mut core, &mut peer, n); }
    assert_eq!((core.monitor_owed, core.scanout.presented.len()), (Some(MonitorPicture::Desktop), 0));
    core.scanout.free.push_back(1);
    let front = core.front;
    core.service();
    assert!(matches!(core.finishing.back(), Some(Finishing::Monitor { scanout: 1, source, .. }) if *source == front));
    assert_eq!(render_size(&peer, peer.kicks()), (64, 64));

    // The next frame draws beside the copy, in another buffer.
    queue_frame(&mut core, 6);
    settle(&mut core);
    assert!(core.finishing.iter().any(|f| matches!(f, Finishing::Frame { scanout: Some(i), .. } if Some(*i) != front)));
    peer.retire(peer.kicks() - 1);
    core.service();
    assert_eq!(core.scanout.presented, [1]);
    peer.retire(peer.kicks());
    core.service();
    assert_eq!(newest().frame, 6);
    core.done.clear();

    // The panels go off and on without another swapchain.
    let screen = core.drawn().to_vec();
    core.display_command(7, 61, virtual_display("128x64@60", "off"));
    core.scanout.free.push_back(0);
    core.service();
    finish_copy(&mut core, &mut peer);
    core.display_command(7, 62, virtual_display("128x64@60", "mirror"));
    core.scanout.free.push_back(1);
    core.service();
    finish_copy(&mut core, &mut peer);
    assert_eq!(answers(&mut core), [(7, 61, None), (7, 62, None)]);
    assert_eq!((core.drawn(), &core.scanout.presented[..]), (&screen[..], &[1, 0, 1][..]));

    // The monitor's own mode changes under the virtual desktop.
    core.scanout.resized = Some(vec![fb(2, 0x11_0000_0000, 128), fb(3, 0x11_0000_0000, 128)]);
    core.display_command(7, 63, mode("1920x1080@120"));
    core.scanout.free.push_back(0);
    core.service();
    assert_eq!(answers(&mut core), [(7, 63, None)]);
    assert_eq!((core.drawn(), display_period_ns()), (&screen[..], 16_666_666), "the desktop keeps its screen and clock");
    core.service();
    assert_eq!(render_size(&peer, peer.kicks()), (128, 64), "the new buffers get the picture");
    finish_copy(&mut core, &mut peer);
    core.display_command(7, 64, DisplayCommand::Virtual(None));
    core.service();
    assert_eq!((core.display.width(), display_period_ns()), (128, 1_000_000_000_000 / 119_880));
    core.before_exit();
    assert_eq!((peer.live_pages(), &core.scanout.released[..]), (0, &[][..]));
}

/// The command spans of the passes the desktop has queued.
fn spans(core: &TestCore) -> Vec<Vec<std::ops::Range<u64>>> {
    core.commands.desktop.iter().filter_map(|q| match &q.command {
        Command::Pass(_, pass) => Some(pass.segments.iter().map(|s| s.chunk.off..s.chunk.off + s.chunk.bytes).collect()),
        _ => None,
    }).collect()
}

fn presented(core: &mut TestCore) -> Vec<u64> {
    std::mem::take(&mut core.done).into_iter().filter_map(|d| match d {
        Done::Frame { frame, presented: Some(_), .. } => Some(frame),
        _ => None,
    }).collect()
}

#[test]
fn two_desktop_frames_are_in_flight_in_buffers_of_their_own_and_show_in_order() {
    let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
    // With and without a monitor on the wire: the display lends no buffer either way.
    for plugged in [true, false] {
        let mut peer = Peer::new();
        let mut core = core(&peer, []);
        if !plugged { core.monitor = None; }
        core.display_command(7, 90, virtual_display("128x64@60", "mirror"));
        settle(&mut core);
        core.done.clear();

        for n in 1..=3 { queue_frame(&mut core, n); }
        let spans = spans(&core);
        for (i, a) in spans.iter().enumerate() {
            for b in spans[..i].iter().flatten() {
                assert!(a.iter().all(|a| a.end <= b.start || b.end <= a.start), "two passes share command memory");
            }
        }
        settle(&mut core);
        assert_eq!(peer.kicks(), 2, "the third frame waits for a buffer");
        let held: Vec<usize> = core.held_buffers().collect();
        assert!(held.len() == 2 && held[0] != held[1], "{held:?}");
        assert_ne!(peer.commands(1), peer.commands(2), "a work slot each");
        assert!(SCANOUT.try_read().is_none_or(|r| held.iter().all(|&i| core.drawn()[i].pa != r.surface.phys_addr)), "an unfinished frame is encoded");

        // The younger one ends first: it shows after the older one.
        peer.retire(2);
        settle(&mut core);
        assert_eq!((presented(&mut core), peer.kicks()), (vec![], 2));
        peer.retire(1);
        settle(&mut core);
        assert_eq!((presented(&mut core), core.front, newest().frame), (vec![1, 2], Some(held[1]), 2));

        // The encoder keeps frame 2 while newer ones come: one buffer is left to draw then.
        let read = SCANOUT.try_read().unwrap();
        for n in 4..=6 { queue_frame(&mut core, n); }
        for n in 3..=6 {
            settle(&mut core);
            let shown = core.front == Some(held[1]);
            assert_eq!(core.held_buffers().count(), if shown { 2 } else { 1 }, "frame {n}");
            assert!(core.held_buffers().all(|i| core.drawn()[i].pa != read.surface.phys_addr), "frame {n} draws what the encoder reads");
            peer.retire(n);
            settle(&mut core);
            assert_eq!(presented(&mut core), [n as u64]);
        }
        drop(read);
        for n in 7..=8 { queue_frame(&mut core, n); }
        settle(&mut core);
        assert_eq!((core.held_buffers().count(), core.scanout.presented.len(), core.scanout.released.len()), (2, 0, 0));
        for n in 7..=8 { peer.retire(n); }
        settle(&mut core);
        assert_eq!(presented(&mut core), [7, 8]);
        assert!(core.fault.is_none());
        core.before_exit();
        assert_eq!(peer.live_pages(), 0);
    }
}

#[test]
fn the_displays_own_buffers_are_drawn_one_at_a_time() {
    let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut peer = Peer::new();
    let mut core = core(&peer, []);
    core.scanout.free.extend([0, 1]);
    for n in 1..=2 { queue_frame(&mut core, n); }
    settle(&mut core);
    assert_eq!((peer.kicks(), core.scanout.free.len()), (1, 1));
    peer.retire(1);
    settle(&mut core);
    assert_eq!((peer.kicks(), &core.scanout.presented[..]), (2, &[0][..]));
    peer.retire(2);
    settle(&mut core);
    assert_eq!(core.scanout.presented, [0, 1]);
    core.before_exit();
}

#[test]
fn a_virtual_mode_resizes_the_screen_and_a_refused_one_keeps_it() {
    let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut peer = Peer::new();
    let mut core = core(&peer, []);
    core.display_command(7, 70, virtual_mode("128x64@30"));
    assert!(answers(&mut core)[0].2.as_deref().is_some_and(|e| e.contains("no virtual display")));
    core.display_command(9, 71, virtual_display("128x64@30", "off"));
    assert!(answers(&mut core)[0].2.as_deref().is_some_and(|e| e.contains("does not own the display")));
    core.display_command(7, 72, virtual_display("128x64@30", "off"));
    core.service();
    draw(&mut core, &mut peer, 1);

    // Requests that come faster than the switch: the newest one is drawn, each is answered.
    core.display_command(7, 73, virtual_mode("256x64@30"));
    core.display_command(7, 74, virtual_mode("192x128@60"));
    core.display_command(7, 75, virtual_mode("192x128@60"));
    core.service();
    assert_eq!(answers(&mut core), [(7, 73, None), (7, 75, None), (7, 74, None)]);
    let asked = VirtualDisplay { width: 192, height: 128, refresh_mhz: 60_000, panels: VirtualPanels::Off };
    assert_eq!((core.wanted_screen(), core.display.width(), core.display.height()), (Some(asked), 192, 128));
    core.service();
    assert_eq!(peer.contiguous(), 1, "the old size is freed");
    draw(&mut core, &mut peer, 2);
    assert_eq!((newest().width, newest().height), (192, 128));

    // Out of memory: refused, and the desktop stays where it is.
    let screen = core.drawn().to_vec();
    peer.limit_contiguous(Some(UAT_PAGE_SIZE));
    core.display_command(7, 76, virtual_mode("512x512@60"));
    core.service();
    assert!(answers(&mut core)[0].2.as_deref().is_some_and(|e| e.contains("no memory for a 512x512")));
    assert_eq!((core.drawn(), core.wanted_screen(), peer.contiguous()), (&screen[..], Some(asked), 1));
    // One block for all buffers does not fit, one for each does.
    core.display_command(7, 77, virtual_mode("64x64@60"));
    core.service();
    core.service();
    assert_eq!((answers(&mut core), peer.contiguous()), (vec![(7, 77, None)], SCREEN_BUFFERS));
    peer.limit_contiguous(None);

    core.display_command(7, 78, virtual_mode("8x8@60"));
    assert!(answers(&mut core)[0].2.is_some());
    assert_eq!(fit_render_size([3840, 2400], SCREEN_MAX), [3840, 2400]);
    assert_eq!(fit_render_size([5120, 2880], SCREEN_MAX), [3840, 2160]);

    // The screen goes with the session that asked for it.
    core.session_closed(7);
    core.service();
    core.service();
    assert_eq!((peer.contiguous(), core.wanted_screen(), core.display.width()), (0, None, 64));
    assert!(core.fault.is_none());
    core.before_exit();
    assert_eq!(peer.live_pages(), 0);
}

#[test]
fn the_boots_first_frame_goes_to_the_display_before_the_desktop_leaves_it() {
    let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut peer = Peer::new();
    let mut core = core(&peer, []);
    ON_APP_FIRST_FRAME_ARMED.store(true, Ordering::Release);
    core.display_command(7, 80, virtual_display("128x64@60", "off"));
    core.service();
    assert!(core.screen.is_none() && core.done.is_empty());
    core.scanout.free.push_back(0);
    draw(&mut core, &mut peer, 1);
    assert_eq!(core.scanout.presented, [0]);
    core.service();
    assert!(core.screen.is_some());
    core.before_exit();
    assert_eq!(peer.live_pages(), 0);
}

#[test]
fn a_virtual_screen_beats_on_its_own_grid_with_or_without_a_display_clock() {
    let _clock = CLOCK.lock().unwrap_or_else(|p| p.into_inner());
    let period = display_period_ns();
    let epoch = ScreenEpoch::default();
    let display: VsyncClock = Arc::new(|| Some((7, 1_000)));
    assert_eq!(vsync_clock(epoch.clone(), Some(display.clone()))(), Some((7, 1_000)));
    assert_eq!(vsync_clock(epoch.clone(), None)(), None);
    set_display_period_ns(5_000_000);
    let start = clock_ns().max(1);
    epoch.store(start, Ordering::Release);
    for clock in [vsync_clock(epoch.clone(), Some(display)), vsync_clock(epoch, None)] {
        let before = clock_ns();
        let (count, latch) = clock().unwrap();
        assert!(latch <= clock_ns() && before < latch + 5_000_000, "the latest tick");
        assert_eq!((latch - start, count), ((count - 1) * 5_000_000, (latch - start) / 5_000_000 + 1), "on the grid, counting");
    }
    set_display_period_ns(period);
}
