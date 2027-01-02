//! Frames that are read while the capture goes on, a capture that starts again, and the exposure.

use super::*;
use crate::regs::*;
use std::boxed::Box;

const LAYOUT: FrameLayout = FrameLayout::unpadded(FrameSize::Full1080, PixelFormat::Raw10In16);
const DIRECTORY: u32 = 0x0100_0000;
const MS: u64 = 1_000_000;

/// A ring whose capture runs, with `power_on`'s clock in the camera.
fn live() -> (Camera, MockIo, FrameRing<'static>) {
    let (mut camera, mut io) = receiver_ready();
    let tables = TableMemory {
        directory: Box::leak(Box::default()),
        directory_physical: DIRECTORY.into(),
        tables: Box::leak(Box::new([PteTable::new(), PteTable::new()])),
        tables_physical: 0x0100_1000,
    };
    let buffers = [0x1000_0000, 0x1800_0000].map(|start| PhysRange { start, len: 1013 * 0x1000 });
    let mut ring = FrameRing::new(LAYOUT, buffers, tables).unwrap();
    ring.arm(&mut camera, &mut io, u32::MAX).unwrap();
    (camera, io, ring)
}

fn next_frame(camera: &mut Camera, io: &mut MockIo, arrivals: &[u32]) -> Result<Option<u8>, CameraError> {
    let mut irq = MockIrq::new(io, arrivals);
    camera.next_frame(io, &mut irq, MS)
}

#[test]
fn the_next_frame_is_one_that_ends_after_the_call() {
    let (mut camera, mut io, _ring) = live();
    // Both slots have ended since the last look, which is no error for a caller that skips frames.
    for (stale, arrivals, slot) in [(bit(0) | bit(8) | bit(1) | bit(9), [bit(0), bit(8)], 0), (bit(8), [bit(1), bit(9)], 1), (0, [0x202, 0], 1)] {
        io.regs.insert(VICAP_INTSTAT, stale);
        let mut irq = MockIrq::new(&io, &arrivals);
        assert_eq!(camera.next_frame(&mut io, &mut irq, 50 * MS), Ok(Some(slot)));
        assert!(irq.timeouts.iter().all(|&timeout| timeout == 50 * MS));
    }
    assert_eq!(camera.stats(), Some(CaptureStats { frames: 3, bad_frames: 0, consecutive_bad: 0 }));

    // An overflow ahead of the wait may be this frame's. Two bad ones in a row ask for a restart.
    for (stale, arrivals, restart) in [(bit(16), [bit(8), 0], false), (0, [bit(8) | bit(9), 0], true)] {
        io.regs.insert(VICAP_INTSTAT, stale);
        assert_eq!(next_frame(&mut camera, &mut io, &arrivals), Ok(None));
        assert_eq!(camera.stats().unwrap().needs_restart(), restart);
    }
    // A camera that says nothing costs one wait, and endless errors a few.
    let mut irq = MockIrq::new(&io, &[]);
    assert_eq!(camera.next_frame(&mut io, &mut irq, MS), Err(CameraError::Deadline));
    assert_eq!(irq.timeouts.len(), 1);
    assert_eq!(next_frame(&mut camera, &mut io, &[bit(16); 9]), Err(CameraError::Deadline));
    assert_eq!(camera.phase(), Phase::Capturing);
    io.regs.insert(MMU_STATUS, MMU_PAGING | MMU_FAULT);
    assert_eq!(camera.next_frame(&mut io, &mut irq, MS), Err(CameraError::MmuFault(3)));
    assert_eq!(camera.phase(), Phase::Quarantined);
}

#[test]
fn a_frame_is_whole_until_its_slot_starts_again() {
    for (pending, whole) in [(0, [true, true]), (bit(1), [true, false]), (bit(1) | bit(9), [true, false]), (bit(1) | bit(9) | bit(0), [false, false])] {
        let (mut camera, mut io, _ring) = live();
        io.regs.insert(VICAP_INTSTAT, pending);
        for slot in [0, 1] { assert_eq!(camera.is_frame_whole(&mut io, slot), Ok(whole[usize::from(slot)]), "{pending:#x}"); }
        assert_eq!(io.get(VICAP_INTSTAT), pending, "left for the next wait");
        io.regs.insert(MMU_STATUS, 0);
        assert_eq!(camera.is_frame_whole(&mut io, 0), Err(CameraError::MmuFault(0)));
        assert_eq!((camera.phase(), io.get(VICAP_CTRL0) & CTRL0_ENABLE), (Phase::Quarantined, 0));
    }
}

#[test]
fn a_halted_capture_starts_again_without_ever_leaving_its_confinement() {
    let (mut camera, mut io, mut ring) = live();
    assert_eq!(ring.rearm(&mut camera, &mut io, RECEIVER, 1), Err(CameraError::WrongPhase(Phase::Capturing)));
    for _ in 0..3 {
        camera.abort(&mut io).unwrap();
        camera.hold_sensor(&mut io).unwrap();
        let unpowered = Err(CameraError::WrongPhase(Phase::Quarantined));
        assert_eq!(ring.rearm(&mut camera, &mut io, RECEIVER, 1), unpowered);
        io.writes.clear();
        camera.power_on(&mut io, &mut gc2093(), MCLK_27M).unwrap();
        assert_eq!((camera.phase(), camera.page_table()), (Phase::Quarantined, Some(DIRECTORY)));
        ring.rearm(&mut camera, &mut io, RECEIVER, u32::MAX).unwrap();
        assert_eq!((camera.phase(), camera.stats()), (Phase::Capturing, Some(CaptureStats::default())));
        // The MMU is left alone, and of the resets only the host's is used.
        assert!(io.writes.iter().all(|&(address, _)| !(MMU_TABLE..=MMU_INT_MASK).contains(&address)));
        let resets: Vec<_> = io.writes.iter().filter(|write| write.0 == CRU_RESET_VI).map(|write| write.1).collect();
        assert_eq!(resets, [0x8000_8000, 0x8000_0000]);
        assert_eq!((io.get(MMU_STATUS), io.get(VICAP_MIPI_CTRL) & MIPI_CTRL_DMA_IDLE), (MMU_PAGING, 0));
        assert_eq!(VICAP_FRAME_ADDR.map(|address| io.get(address)), ring.map().frames().map(|frame| frame.start));
        assert_eq!(io.writes.last(), Some(&(VICAP_CTRL0, 0xac03)));
        camera.start_stream(&mut gc2093(), &mut Gc2093Minimal::new(RECEIVER)).unwrap();
        camera.stop_stream(&mut gc2093(), &mut Gc2093Minimal::new(RECEIVER)).unwrap();
        assert_eq!(next_frame(&mut camera, &mut io, &[bit(8)]), Ok(Some(0)));
    }
}

#[test]
fn a_start_that_fails_again_leaves_the_capture_halted() {
    let held = || {
        let (mut camera, mut io, ring) = live();
        camera.abort(&mut io).unwrap();
        camera.hold_sensor(&mut io).unwrap();
        camera.power_on(&mut io, &mut gc2093(), MCLK_27M).unwrap();
        (camera, io, ring)
    };
    for stuck in [CRU_RESET_VI, PHY_LANE_ENABLE, VICAP_MIPI_CTRL, VICAP_CTRL1, VICAP_CTRL0] {
        let (mut camera, mut io, mut ring) = held();
        io.stuck = Some(stuck);
        // Else the values from before would read back.
        if matches!(stuck, VICAP_CTRL0 | VICAP_CTRL1) { io.regs.insert(stuck, 0); }
        let result = ring.rearm(&mut camera, &mut io, RECEIVER, 1);
        assert!(matches!(result, Err(CameraError::Readback { address, .. }) if address == stuck), "{result:x?}");
        assert_eq!((camera.phase(), io.get(VICAP_CTRL0) & CTRL0_ENABLE, io.get(MMU_STATUS)), (Phase::Quarantined, 0, MMU_PAGING));
        io.stuck = None;
        ring.rearm(&mut camera, &mut io, RECEIVER, 1).unwrap();
    }
    // The host stays in reset: nothing touches it, which the mock checks.
    let (mut camera, mut io, mut ring) = held();
    io.lost = Some((CRU_RESET_VI, 0x8000_0000));
    assert!(ring.rearm(&mut camera, &mut io, RECEIVER, 1).is_err());
    camera.hold_sensor(&mut io).unwrap();

    // Once the DMA may have left its buffers, there is no other capture, whatever the MMU shows then.
    let (mut camera, mut io, mut ring) = held();
    io.regs.insert(MMU_STATUS, MMU_PAGING | MMU_FAULT);
    assert_eq!(ring.rearm(&mut camera, &mut io, RECEIVER, 1), Err(CameraError::MmuFault(3)));
    io.regs.insert(MMU_STATUS, MMU_PAGING);
    io.writes.clear();
    assert_eq!(ring.rearm(&mut camera, &mut io, RECEIVER, 1), Err(CameraError::MmuFault(3)));
    assert!(io.writes.is_empty());
}

#[test]
fn exposure_goes_to_its_two_registers_within_its_limits() {
    let sensor = Gc2093Minimal::new(RECEIVER);
    for (lines, set) in [(0, 100), (0x0234, 0x0234), (u16::MAX, 1340)] {
        let mut i2c = gc2093();
        assert_eq!(sensor.set_exposure(&mut i2c, lines), Ok(set));
        let [high, low] = set.to_be_bytes();
        assert_eq!(i2c.writes, [[0, 3, high], [0, 4, low]]);
    }
}

/// A frame of one colour, as raw lines.
fn metered([red, green, blue]: [u16; 3], bayer: BayerOrder) -> Meter {
    let quad = match bayer {
        BayerOrder::Rggb => [red, green, green, blue],
        BayerOrder::Grbg => [green, red, blue, green],
        BayerOrder::Gbrg => [green, blue, red, green],
        BayerOrder::Bggr => [blue, green, green, red],
    };
    let mut block = Vec::new();
    for pair in [[quad[0], quad[1]], [quad[2], quad[3]]] {
        for _ in 0..960 { block.extend(pair.iter().flat_map(|pixel| pixel.to_le_bytes())); }
    }
    let mut meter = Meter::default();
    for _ in 0..180 { meter.add(&block, 3840, bayer); }
    meter
}

/// The mean luma of 255 that a scene gets.
fn shown(auto: &AutoExposure, scene: [u16; 3]) -> u32 {
    let Correction { black, gain } = auto.correction();
    let [r, g, b] = core::array::from_fn(|colour| crate::convert::level(scene[colour].into(), 1, black[colour], gain[colour]) >> 2);
    77 * r + 150 * g + 29 * b >> 8
}

#[test]
fn the_first_frame_sets_gains_that_make_a_dim_room_bright_and_grey() {
    // The means of the first capture on the robot were about these.
    let scene = [170, 200, 150];
    for bayer in [BayerOrder::Rggb, BayerOrder::Grbg, BayerOrder::Gbrg, BayerOrder::Bggr] {
        let mut auto = AutoExposure::new(50);
        assert!(!auto.has_gains() && auto.correction() == Correction { black: [50; 3], gain: [256; 3] });
        assert_eq!(auto.follow(&metered(scene, bayer)), None);
        let [r, g, b] = auto.correction().gain;
        assert_eq!((r, g, b), (981, 785, 1177), "150 / 120 and 150 / 100 of green's");
        assert!(auto.has_gains() && (113..=115).contains(&shown(&auto, scene)), "{}", shown(&auto, scene));
    }
    // Limits: a black picture, a red one, and one that is all white.
    for (scene, gains) in [([0; 3], [1024; 3]), ([1023, 50, 50], [402, 536, 536]), ([1023; 3], [256; 3])] {
        let mut auto = AutoExposure::new(50);
        auto.follow(&metered(scene, BayerOrder::Rggb));
        assert_eq!(auto.correction().gain, gains);
    }
    assert_eq!(AutoExposure::new(50).follow(&Meter::default()), None, "a frame without lines");
}

#[test]
fn exposure_follows_the_light_and_settles() {
    let mut auto = AutoExposure::new(50);
    // The levels above black that the full exposure gives: a dim room, a lamp, and the room again.
    for (light, exposures) in [(150, 1340..=1346), (2_000, 300..=350), (40_000, 100..=100), (150, 1200..=1340)] {
        let (mut last, mut changes) = (0, 0);
        for frame in 0..100 {
            let level = (50 + u32::from(auto.exposure()) * light / 1346).min(1023) as u16;
            let scene = [level; 3];
            last = shown(&auto, scene);
            if let Some(lines) = auto.follow(&metered(scene, BayerOrder::Rggb)) {
                assert!(lines <= auto.exposure() * 2 && lines >= auto.exposure() / 2);
                auto.exposure_is(lines);
                changes = frame;
            }
        }
        assert!(exposures.contains(&auto.exposure()), "{light}: {}", auto.exposure());
        assert!(changes < 50, "{light}: still changes");
        assert!(light == 40_000 || (100..=130).contains(&last), "{light}: {last}");
    }
}

#[test]
fn a_gain_moves_part_of_the_way_in_each_frame() {
    let mut auto = AutoExposure::new(50);
    auto.follow(&metered([510; 3], BayerOrder::Rggb));
    assert_eq!(auto.correction().gain, [256; 3]);
    let mut last = 256;
    for _ in 0..30 {
        auto.follow(&metered([165; 3], BayerOrder::Rggb));
        let now = auto.correction().gain[1];
        assert!(now >= last && now - last <= 192, "{last} to {now}");
        last = now;
    }
    assert!((1020..=1024).contains(&last), "{last}");
}
