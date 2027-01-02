//! The clock choice, the stop state probe, the page table, the ring, and the stream hooks.

use super::*;
use crate::iommu::pack_address;
use std::boxed::Box;

const DIRECTORY: u64 = 0x0100_0000;
const TABLES: u64 = 0x0100_1000;
/// 1013 pages hold the 1012.5 pages of a frame.
const FRAME_LEN: u64 = 1013 * 0x1000;
const BUFFERS: [PhysRange; 2] =
    [PhysRange { start: 0x1000_0000, len: FRAME_LEN }, PhysRange { start: 0x1800_0000, len: FRAME_LEN }];
const LAYOUT: FrameLayout = FrameLayout::unpadded(FrameSize::Full1080, PixelFormat::Raw10In16);
const PRESENT: u32 = 1;
const IDLE: RetirementEvidence = RetirementEvidence::DocumentedIdle;

struct Tables {
    directory: Box<DteTable>,
    tables: Vec<PteTable>,
}

impl Tables {
    fn new(count: usize) -> Self {
        Self { directory: Box::default(), tables: (0..count).map(|_| PteTable::new()).collect() }
    }

    fn memory(&mut self) -> TableMemory<'_> {
        TableMemory {
            directory: &mut self.directory,
            directory_physical: DIRECTORY,
            tables: &mut self.tables,
            tables_physical: TABLES,
        }
    }

    fn walk(&self, iova: u32) -> Option<u64> {
        walk(&self.directory, &self.tables, TABLES, iova)
    }
}

/// One MMU translation, from the raw entries and physical addresses alone.
fn walk(directory: &DteTable, tables: &[PteTable], tables_physical: u64, iova: u32) -> Option<u64> {
    let directory = directory.entries()[(iova >> 22) as usize];
    if directory & PRESENT == 0 {
        return None;
    }
    let table = (u64::from(directory & 0xffff_f000) - tables_physical) / 0x1000;
    let entry = tables[table as usize].entries()[(iova >> 12 & 0x3ff) as usize];
    (entry & PRESENT != 0).then(|| u64::from(entry & 0xffff_f000 | iova & 0xfff))
}

/// Writes `lines` lines of 1920 pixels into a slot as the armed VICAP does: from the slot's address
/// register, `stride_unit` times its stride register apart, through the table in the MMU's register.
/// Returns the pages it reached, and raises a fault where it left the map.
fn dma(io: &mut MockIo, map: &FrameMap, slot: usize, stride_unit: u32, lines: u32) -> Vec<u64> {
    assert_eq!((io.get(MMU_TABLE), io.get(MMU_STATUS)), (map.directory(), MMU_PAGING));
    assert_eq!(io.get(VICAP_CTRL0) & CTRL0_ENABLE, CTRL0_ENABLE);
    let (directory, tables) = map.levels();
    let (start, stride) = (io.get(VICAP_FRAME_ADDR[slot]), io.get(VICAP_FRAME_STRIDE[slot]) * stride_unit);
    let mut reached = Vec::new();
    for line in 0..lines {
        let first = start + line * stride;
        let last = first + 3840 - 1;
        for page in first >> 12..=last >> 12 {
            let iova = first.max(page << 12);
            let Some(physical) = walk(directory, tables, TABLES, iova) else {
                *io.regs.get_mut(&MMU_STATUS).unwrap() |= MMU_FAULT;
                io.regs.insert(MMU_FAULT_ADDRESS, iova);
                return reached;
            };
            reached.push(physical & !0xfff);
        }
    }
    reached
}

fn mapped() -> (Tables, [DmaRange; 2]) {
    let mut tables = Tables::new(2);
    let frames = FrameMap::build(tables.memory(), BUFFERS).unwrap().frames();
    (tables, frames)
}

#[test]
fn mclk_comes_from_the_crystal_or_the_gpll() {
    for (mclk, write, hz) in [(MclkSource::Osc24Mhz, 0xff00_8000, 24_000_000), (MCLK_27M, 0xff00_2b00, 27_000_000)] {
        let (mut camera, mut io) = (Camera::new(), MockIo::new());
        // What the loader leaves: a source without a meaning.
        io.regs.insert(CRU_CLKSEL_CIF_OUT, 0xc001);
        camera.power_on(&mut io, &mut gc2093(), mclk).unwrap();
        let selects: Vec<_> = io.writes.iter().filter(|write| write.0 == CRU_CLKSEL_CIF_OUT).collect();
        assert_eq!(selects, [&(0xfdd2_018c, write)]);
        // The clock is stopped while its source changes.
        let stopped = io.position(CRU_GATE_CSI, 0x0100_0100);
        let selected = io.position(CRU_CLKSEL_CIF_OUT, write);
        assert!(stopped < selected && selected < io.position(CRU_GATE_CSI, 0x0100_0000));
        assert_eq!((mclk.hz(), io.get(CRU_CLKSEL_CIF_OUT)), (hz, write & 0xffff | 1));
    }
}

fn assert_receiver_down(io: &MockIo, routing: (u32, u32)) {
    assert_eq!(io.get(CRU_RESET_VI), RESET_RECEIVER);
    assert_eq!(io.get(CRU_GATE_VI), GATE_VICAP);
    assert_eq!((io.get(CRU_GATE_CSI) & GATE_CSI_HOST, io.get(CRU_GATE_PHY)), (GATE_CSI_HOST, GATE_PHY));
    assert_eq!((io.get(GRF_VI_CON0), io.get(GRF_VI_CON1)), routing);
    assert_eq!((io.get(PHY_LANE_ENABLE), io.get(HOST_RUN)), (0, 0));
}

#[test]
fn stop_state_probe_reports_and_takes_everything_down() {
    for observed_only_with_host_running in [false, true] {
        let (mut camera, mut io) = (Camera::new(), MockIo::new());
        io.phy_state_needs_host = observed_only_with_host_running;
        io.regs.extend([(GRF_VI_CON0, 0x50f), (GRF_VI_CON1, 0x1080), (HOST_ERRORS2, bit(8)), (HOST_VERSION, 0x3133_302a), (HOST_CONTROL, 0x0c20_4000)]);
        // Data IDs that do not take are only reported.
        io.stuck = observed_only_with_host_running.then_some(HOST_DATA_IDS1);
        let found = camera.probe_stop_state(&mut io, RECEIVER).unwrap();
        let errors = ReceiverErrors { errors1: 0, errors2: bit(8) };
        let host = HostRegisters { version: 0x3133_302a, lanes: 1, run: 1, phy_state: PHY_STATE_STOPPED, data_ids1: 0, control: 0x0c20_4000 };
        let data_ids1_written = if observed_only_with_host_running { 0 } else { 0x2b };
        assert_eq!(found, StopState { before_lane_count: PHY_STATE_STOPPED, host, data_ids1_written, observed_only_with_host_running, errors });
        for write in [(0xfdc6_0344, 0x1880_0000), (0xfdc6_0340, 0x01f0_0130), (0xfe87_0000, 0x4d), (0xfe87_0160, 0x10)] {
            assert!(io.writes.contains(&write));
        }
        assert_receiver_down(&io, (0x50f, 0x1080));
        assert_eq!(camera.phase(), Phase::Off);
        // Neither a sensor pin nor the sensor's clock, and no capture.
        assert!(io.writes.iter().all(|write| !matches!(write.0 >> 16, 0xfe76 | 0xfe77) && write.0 != CRU_CLKSEL_CIF_OUT));
        assert!(io.writes.iter().all(|write| write.0 != VICAP_CTRL0));
    }
}

#[test]
fn pin_levels_are_read_at_the_pads() {
    let mut io = MockIo::new();
    let error = CameraError::Readback { address: CRU_GATE_GPIO, expected: 0, found: GATE_GPIO3_GPIO4 };
    assert_eq!(pin_levels(&mut io), Err(error), "without a clock");
    io.regs.insert(CRU_GATE_GPIO, 0);
    // What the SoC drives does not count, nor does any other pad.
    io.regs.extend([(GPIO4_DATA_H, PIN_RESET), (GPIO3_DATA_H, PIN_PWDN)]);
    for (gpio4, gpio3, reset, pwdn) in [(!(1 << 17), !(1 << 22), false, false), (1 << 17, 0, true, false), (0, 1 << 22, false, true)] {
        io.regs.extend([(0xfe77_0070, gpio4), (0xfe76_0070, gpio3)]);
        assert_eq!(pin_levels(&mut io), Ok(PinLevels { reset, pwdn }));
    }
    assert!(io.writes.is_empty());
}

#[test]
fn stop_state_probe_takes_everything_down_after_an_error() {
    // Each lane that is not at rest ends the probe with the last state read.
    for missing in [bit(4), bit(5), bit(10)] {
        let (mut camera, mut io) = sensor_ready();
        let state = PHY_STATE_STOPPED & !missing;
        io.regs.insert(HOST_PHY_STATE, state);
        assert_eq!(camera.probe_stop_state(&mut io, RECEIVER), Err(CameraError::LanesNotStopped(state)));
        assert_receiver_down(&io, (0, 0));
        assert_eq!(camera.phase(), Phase::SensorReady);
        io.regs.insert(HOST_PHY_STATE, PHY_STATE_STOPPED);
        camera.probe_stop_state(&mut io, RECEIVER).unwrap();
        camera.start_receiver(&mut io, RECEIVER).unwrap();
    }
    for stuck in [PHY_SETTLE_DATA1, PHY_LANE_ENABLE, HOST_LANES, GRF_VI_CON0] {
        let (mut camera, mut io) = sensor_ready();
        io.stuck = Some(stuck);
        let result = camera.probe_stop_state(&mut io, RECEIVER);
        assert!(matches!(result, Err(CameraError::Readback { address, .. }) if address == stuck));
        assert_receiver_down(&io, (0, 0));
    }
    // A reset that does not take fails the bring-up and then the teardown.
    let (mut camera, mut io) = sensor_ready();
    (io.stuck, io.stuck_bits) = (Some(CRU_RESET_VI), RESET_CSI_HOST);
    let found = RESET_RECEIVER & !RESET_CSI_HOST;
    let error = CameraError::Readback { address: CRU_RESET_VI, expected: RESET_RECEIVER, found };
    assert_eq!(camera.probe_stop_state(&mut io, RECEIVER), Err(error));
    assert_eq!(io.get(CRU_GATE_VI) & GATE_VICAP, GATE_VICAP);
    assert_eq!((camera.phase(), camera.probe_failure()), (Phase::ReceiverStopping, Some(error)));
}

#[test]
fn failed_probe_teardown_is_reported_and_repeated() {
    // The lanes never stop, and then one step of the teardown is lost.
    let routing_lost = CameraError::Readback { address: GRF_VI_CON0, expected: 0x100, found: 0x130 };
    let lanes_on = CameraError::Readback { address: PHY_LANE_ENABLE, expected: 0, found: 0x4c };
    let reset_lost = CameraError::Readback { address: CRU_RESET_VI, expected: RESET_RECEIVER, found: 0 };
    let gate_open = CameraError::Readback { address: CRU_GATE_CSI, expected: GATE_CSI_HOST, found: 0 };
    let cases = [
        ((GRF_VI_CON0, 0x01f0_0100), routing_lost),
        ((PHY_LANE_ENABLE, 0), lanes_on),
        ((CRU_RESET_VI, RESET_RECEIVER << 16 | RESET_RECEIVER), reset_lost),
        ((CRU_GATE_CSI, GATE_CSI_HOST << 16 | GATE_CSI_HOST), gate_open),
    ];
    for (lost, error) in cases {
        for sensor_on in [false, true] {
            let (mut camera, mut io) = if sensor_on { sensor_ready() } else { (Camera::new(), MockIo::new()) };
            let before = camera.phase();
            io.regs.extend([(GRF_VI_CON0, 0x50f), (GRF_VI_CON1, 0x1080), (HOST_PHY_STATE, 0)]);
            if lost.0 == CRU_RESET_VI {
                // Only the teardown's reset is lost, not the one of the bring-up.
                io.lost_after_host_run = Some(lost);
            } else {
                io.lost = Some(lost);
            }
            assert_eq!(camera.probe_stop_state(&mut io, RECEIVER), Err(error));
            assert_eq!(camera.probe_failure(), Some(CameraError::LanesNotStopped(0)));
            // The PHY keeps its clock exactly while its lanes may be on.
            assert_eq!(io.get(CRU_GATE_PHY) == 0, lost.0 == PHY_LANE_ENABLE);

            // Nothing but another attempt goes on, and it fails for as long as the write is lost.
            let stopping = CameraError::WrongPhase(Phase::ReceiverStopping);
            assert_eq!(camera.probe_stop_state(&mut io, RECEIVER), Err(stopping));
            assert_eq!(camera.start_receiver(&mut io, RECEIVER), Err(stopping));
            assert_eq!(camera.power_off(&mut io), Err(stopping));
            assert_eq!(camera.stop_receiver(&mut io), Err(error));
            (io.lost, io.lost_after_host_run) = (None, None);
            camera.stop_receiver(&mut io).unwrap();
            assert_receiver_down(&io, (0x50f, 0x1080));
            assert_eq!(camera.phase(), before);
            io.regs.insert(HOST_PHY_STATE, PHY_STATE_STOPPED);
            camera.probe_stop_state(&mut io, RECEIVER).unwrap();
            assert_eq!(camera.probe_failure(), None);
        }
    }
}

#[test]
fn early_probe_failure_turns_off_lanes_that_were_on() {
    let error = CameraError::Readback { address: CRU_CLKSEL_VI, expected: CLKSEL_VI_VALUE, found: 0 };
    let probe = |phy_in_reset: bool, lost| {
        let (mut camera, mut io) = (Camera::new(), MockIo::new());
        io.regs.extend([(CRU_GATE_PHY, 0), (PHY_LANE_ENABLE, 0x4d), (CRU_RESET_PHY, if phy_in_reset { RESET_PHY } else { 0 })]);
        (io.stuck, io.lost) = (Some(CRU_CLKSEL_VI), lost);
        let result = camera.probe_stop_state(&mut io, RECEIVER);
        assert_eq!(camera.probe_failure(), Some(error));
        (camera, io, result)
    };
    let (camera, io, result) = probe(false, None);
    assert_eq!((result, camera.phase()), (Err(error), Phase::Off));
    assert_eq!((io.get(PHY_LANE_ENABLE), io.get(CRU_GATE_PHY)), (0, GATE_PHY));

    // Lanes that stay on keep the PHY's clock, and only another attempt goes on.
    let (mut camera, mut io, result) = probe(false, Some((PHY_LANE_ENABLE, 0)));
    let lanes_on = Err(CameraError::Readback { address: PHY_LANE_ENABLE, expected: 0, found: 0x4c });
    assert_eq!(result.map(|_| ()), lanes_on);
    assert_eq!((camera.phase(), io.get(CRU_GATE_PHY)), (Phase::ReceiverStopping, 0));
    assert_eq!(camera.stop_receiver(&mut io), lanes_on);
    io.lost = None;
    camera.stop_receiver(&mut io).unwrap();
    assert_eq!((camera.phase(), io.get(PHY_LANE_ENABLE), io.get(CRU_GATE_PHY)), (Phase::Off, 0, GATE_PHY));

    // The registers of a PHY in reset are out of reach.
    let (camera, io, result) = probe(true, None);
    assert_eq!((result, camera.phase()), (Err(error), Phase::Off));
    assert!(io.writes.iter().all(|write| write.0 != PHY_LANE_ENABLE));
}

#[test]
fn stop_state_probe_needs_safe_pads_power_and_an_idle_receiver() {
    let refused = |io: &mut MockIo, camera: &mut Camera, rate| {
        io.writes.clear();
        let error = camera.probe_stop_state(io, ReceiverConfig { lane_mbps: rate, ..RECEIVER }).unwrap_err();
        assert!(io.writes.is_empty());
        error
    };
    let mut io = MockIo::new();
    io.regs.insert(PMU_GRF_VSEL_3V3, VCCIO6_3V3);
    let unsafe_voltage = CameraError::UnsafeIoVoltage { low: VCCIO6_1V8, high: VCCIO6_3V3 };
    assert_eq!(refused(&mut io, &mut Camera::new(), 650), unsafe_voltage);
    for (address, value) in PD_VI_STOPPED {
        let mut io = MockIo::new();
        io.regs.insert(address, value);
        assert_eq!(refused(&mut io, &mut Camera::new(), 650), CameraError::PowerDomainOff);
    }
    assert_eq!(refused(&mut MockIo::new(), &mut Camera::new(), 200), CameraError::LaneRate(200));
    // Its reset would take the paging away from a running capture.
    let (mut camera, mut io) = capturing(4);
    assert_eq!(refused(&mut io, &mut camera, 650), CameraError::WrongPhase(Phase::Capturing));
    camera.abort(&mut io).unwrap();
    assert_eq!(refused(&mut io, &mut camera, 650), CameraError::WrongPhase(Phase::Quarantined));
}

#[test]
fn page_table_entries_have_the_iommu_v2_form() {
    assert_eq!(pack_address(0x3fff_f000), 0x3fff_f000);
    // PA[39:32] goes to bits [11:4].
    assert_eq!(pack_address(0xab_1234_5000), 0x1234_5ab0);

    let (tables, frames) = mapped();
    assert_eq!(frames.map(|frame| frame.start), [0x8000_1000, 0x803f_7000]);
    let directory = tables.directory.entries();
    assert_eq!((directory[0x200], directory[0x201]), (TABLES as u32 | 1, TABLES as u32 + 0x1000 | 1));
    assert_eq!(directory.iter().filter(|entry| **entry != 0).count(), 2);
    let first = tables.tables[0].entries();
    assert_eq!((first[0], first[1], first[1013], first[1014]), (0, 0x1000_0007, 0x1000_0000 + 1012 * 0x1000 | 7, 0));
    assert_eq!(first[1015], 0x1800_0007);
    let pages: usize = tables.tables.iter().map(|table| table.entries().iter().filter(|entry| **entry != 0).count()).sum();
    assert_eq!(pages, 2 * 1013);
}

#[test]
fn only_the_buffers_are_reachable() {
    let (mut tables, frames) = mapped();
    for (frame, buffer) in frames.iter().zip(BUFFERS) {
        let end = frame.start + frame.len;
        for offset in [0, 0x1238, frame.len - 1] {
            assert_eq!(tables.walk(frame.start + offset), Some(buffer.start + u64::from(offset)));
        }
        for guard in [frame.start - 0x1000, frame.start - 1, end, end + 0xfff] {
            assert_eq!(tables.walk(guard), None);
        }
    }
    // Physical addresses fault too, also those of the buffers and the tables.
    for address in [0, 0x0100_0000, 0x1000_0000, 0x1800_0000, 0x3fff_f000, 0xffff_f000] {
        assert_eq!(tables.walk(address), None);
    }
    let sampled: Vec<_> = (0x7ff0_0000..0x80a0_0000).step_by(0x1000).map(|iova| tables.walk(iova)).collect();
    let map = FrameMap::build(tables.memory(), BUFFERS).unwrap();
    assert!((0x7ff0_0000..0x80a0_0000).step_by(0x1000).map(|iova| map.translate(iova)).eq(sampled));
    assert_eq!((map.translate(0), map.translate(u32::MAX)), (None, None));
    // Building again clears what was there.
    let small = BUFFERS.map(|buffer| PhysRange { len: 0x1000, ..buffer });
    drop(FrameMap::build(tables.memory(), small).unwrap());
    let pages = tables.tables.iter().flat_map(|table| table.entries()).filter(|entry| **entry != 0).count();
    assert_eq!(pages, 2);
}

#[test]
fn bad_mappings_are_refused_before_anything_is_written() {
    let [first, second] = BUFFERS;
    let at = |start, len| PhysRange { start, len };
    let directory = at(DIRECTORY, 0x1000);
    let cases = [
        (at(first.start + 64, FRAME_LEN), MapError::Misaligned(at(first.start + 64, FRAME_LEN))),
        (at(first.start, 4_147_200), MapError::Misaligned(at(first.start, 4_147_200))),
        (at(first.start, 0), MapError::Misaligned(at(first.start, 0))),
        (at(0, FRAME_LEN), MapError::OutsideDram(at(0, FRAME_LEN))),
        (at(0x3fff_f000, 0x2000), MapError::OutsideDram(at(0x3fff_f000, 0x2000))),
        (at(u64::MAX - 0xfff, 0x1000), MapError::OutsideDram(at(u64::MAX - 0xfff, 0x1000))),
        (at(second.start + 0x1000, 0x1000), MapError::Overlap(at(second.start + 0x1000, 0x1000), second)),
        (directory, MapError::Overlap(directory, directory)),
        (at(TABLES + 0x1000, 0x1000), MapError::Overlap(at(TABLES + 0x1000, 0x1000), at(TABLES, 0x2000))),
    ];
    let mut tables = Tables::new(2);
    for (bad, error) in cases {
        assert_eq!(FrameMap::build(tables.memory(), [bad, second]).err(), Some(error));
    }
    for count in [0, 1] {
        let mut few = Tables::new(count);
        assert_eq!(FrameMap::build(few.memory(), BUFFERS).err(), Some(MapError::TooFewTables(2)));
    }
    assert!(tables.directory.entries().iter().all(|entry| *entry == 0));
    assert!(tables.tables.iter().all(|table| table.entries().iter().all(|entry| *entry == 0)));
}

#[test]
fn dma_overrun_stops_at_the_guard_page() {
    // Too many lines into each slot, and a stride register that counts in units of 2 bytes instead of 1.
    for (slot, stride_unit, lines) in [(0, 1, 1100), (1, 1, 1100), (0, 2, 1080), (1, 2, 1080)] {
        let mut tables = Tables::new(2);
        let (mut camera, mut io, mut ring) = ring_capturing(&mut tables);
        let buffer = BUFFERS[slot];
        let inside = |pages: &[u64]| pages.iter().all(|page| (buffer.start..buffer.start + buffer.len).contains(page));

        let mut reached = dma(&mut io, ring.map(), slot, 1, 1080);
        assert!(inside(&reached));
        reached.dedup();
        assert_eq!(reached.len(), 1013);
        io.regs.insert(VICAP_INTSTAT, INT_FRAME_END[slot]);
        assert_eq!(camera.service(&mut io).unwrap().ended, EndedFrames::One(slot as u8));

        let reached = dma(&mut io, ring.map(), slot, stride_unit, lines);
        assert!(inside(&reached));
        assert_eq!(reached.last(), Some(&(buffer.start + buffer.len - 0x1000)));
        let status = MMU_PAGING | MMU_FAULT;
        assert_eq!(camera.service(&mut io), Err(CameraError::MmuFault(status)));
        assert_eq!((camera.phase(), io.get(VICAP_CTRL0) & CTRL0_ENABLE), (Phase::Quarantined, 0));
        // The first address past the slot is in its guard page.
        let guard = ring.slots()[slot].iova + buffer.len as u32;
        let loss = camera.containment_loss().unwrap();
        assert_eq!((loss.status, loss.table, loss.address & !0xfff), (status, DIRECTORY as u32, guard));
        assert_eq!(ring.reclaim(&mut camera, &mut io, IDLE), Ok(None));
    }
}

fn ring_capturing(tables: &mut Tables) -> (Camera, MockIo, FrameRing<'_>) {
    let (mut camera, mut io) = receiver_ready();
    let mut ring = FrameRing::new(LAYOUT, BUFFERS, tables.memory()).unwrap();
    ring.arm(&mut camera, &mut io, 4).unwrap();
    (camera, io, ring)
}

#[test]
fn ring_gives_out_the_newest_clean_frame_only_after_retirement() {
    // The events of each service, what is pending at the abort, and the slot with a clean frame.
    let cases: [(&[u32], u32, Option<u8>); 9] = [
        (&[bit(0) | bit(8)], 0, Some(0)),
        (&[bit(0) | bit(8), bit(1) | bit(9)], 0, Some(1)),
        (&[bit(8), bit(9), bit(8)], bit(1), Some(0)),
        (&[], 0, None),
        // Late by a frame, and a frame with an overflow.
        (&[bit(8), bit(8) | bit(9)], 0, None),
        (&[bit(8), bit(9) | bit(16)], 0, None),
        // The newest buffer is being written again, seen by a service or only at the abort.
        (&[bit(8), bit(0)], 0, None),
        (&[bit(8)], bit(0), None),
        (&[bit(8)], bit(9), None),
    ];
    for (events, pending, clean) in cases {
        let mut tables = Tables::new(2);
        let (mut camera, mut io, mut ring) = ring_capturing(&mut tables);
        for bits in events {
            io.regs.insert(VICAP_INTSTAT, *bits);
            camera.service(&mut io).unwrap();
        }
        assert_eq!(ring.reclaim(&mut camera, &mut io, IDLE), Err(CameraError::WrongPhase(Phase::Capturing)));
        io.regs.insert(VICAP_INTSTAT, pending);
        camera.abort(&mut io).unwrap();
        assert_eq!(ring.latest(), None);
        io.stuck = Some(CRU_RESET_VI);
        assert!(ring.reclaim(&mut camera, &mut io, IDLE).is_err());
        assert_eq!(ring.latest(), None);
        io.stuck = None;
        let frame = ring.reclaim(&mut camera, &mut io, IDLE).unwrap().copied();
        assert_eq!(frame.map(|frame| (frame.slot, frame.physical)), clean.map(|slot| (slot, BUFFERS[usize::from(slot)].start)));

        // The next capture takes both slots again.
        camera.start_receiver(&mut io, RECEIVER).unwrap();
        ring.arm(&mut camera, &mut io, 1).unwrap();
        assert_eq!(ring.latest(), None);
    }
}

#[test]
fn ring_does_not_take_over_another_rings_capture() {
    const OTHER_BUFFERS: [PhysRange; 2] =
        [PhysRange { start: 0x2000_0000, len: FRAME_LEN }, PhysRange { start: 0x2800_0000, len: FRAME_LEN }];
    let (mut tables_a, mut tables_b) = (Tables::new(2), Tables::new(2));
    let (mut camera, mut io, mut ring_a) = ring_capturing(&mut tables_a);
    let memory = TableMemory { directory_physical: 0x0200_0000, tables_physical: 0x0200_1000, ..tables_b.memory() };
    let mut ring_b = FrameRing::new(LAYOUT, OTHER_BUFFERS, memory).unwrap();
    assert_eq!(ring_a.map().frames(), ring_b.map().frames());

    io.regs.insert(VICAP_INTSTAT, bit(8));
    camera.service(&mut io).unwrap();
    let other = Err(CameraError::Buffer(BufferError::OtherRing));
    assert_eq!(ring_b.reclaim(&mut camera, &mut io, IDLE), other);
    camera.abort(&mut io).unwrap();
    io.writes.clear();
    assert_eq!(ring_b.reclaim(&mut camera, &mut io, IDLE), other);
    assert!(io.writes.is_empty());
    // Also after a retirement that got only part of the way.
    for stuck in [CRU_RESET_VI, MMU_COMMAND] {
        io.stuck = Some(stuck);
        assert!(ring_a.reclaim(&mut camera, &mut io, IDLE).is_err());
        assert_eq!(ring_b.reclaim(&mut camera, &mut io, IDLE), other);
    }
    assert_eq!((camera.phase(), ring_b.latest()), (Phase::Quarantined, None));
    io.stuck = None;
    let frame = ring_a.reclaim(&mut camera, &mut io, IDLE).unwrap().unwrap();
    assert_eq!(frame.physical, BUFFERS[0].start);
    assert_eq!((camera.phase(), camera.page_table()), (Phase::SensorReady, None));
}

#[test]
fn late_containment_loss_leaves_no_clean_frame() {
    #[derive(Clone, Copy, PartialEq)]
    enum When {
        BeforeAbort,
        BeforeReclaim,
        AfterFailedReset,
    }
    let fault = (MMU_STATUS, MMU_PAGING | MMU_FAULT);
    let cases = [
        (When::BeforeAbort, fault),
        (When::BeforeAbort, (MMU_STATUS, 0)),
        (When::BeforeAbort, (MMU_TABLE, TABLE)),
        (When::BeforeReclaim, fault),
        (When::BeforeReclaim, (MMU_STATUS, 0)),
        (When::BeforeReclaim, (MMU_TABLE, TABLE)),
        (When::AfterFailedReset, fault),
        (When::AfterFailedReset, (MMU_STATUS, 0)),
        (When::AfterFailedReset, (MMU_TABLE, TABLE)),
    ];
    for (when, (register, value)) in cases {
        let mut tables = Tables::new(2);
        let (mut camera, mut io, mut ring) = ring_capturing(&mut tables);
        io.regs.insert(VICAP_INTSTAT, bit(8));
        assert_eq!(camera.service(&mut io).unwrap().ended, EndedFrames::One(0));
        io.regs.insert(MMU_FAULT_ADDRESS, 0x803f_6000);

        if when == When::BeforeAbort {
            io.regs.insert(register, value);
            // The fault is reported, and the DMA is halted all the same.
            assert_eq!(camera.abort(&mut io), Err(CameraError::MmuFault(io.get(MMU_STATUS))));
            assert_eq!((camera.phase(), io.get(VICAP_CTRL0) & CTRL0_ENABLE), (Phase::Quarantined, 0));
        } else {
            camera.abort(&mut io).unwrap();
            assert_eq!(camera.containment_loss(), None);
        }
        if when == When::AfterFailedReset {
            io.stuck = Some(CRU_RESET_VI);
            assert!(ring.reclaim(&mut camera, &mut io, IDLE).is_err());
            io.stuck = None;
        }
        io.regs.insert(register, value);
        let loss = ContainmentLoss { status: io.get(MMU_STATUS), table: io.get(MMU_TABLE), address: 0x803f_6000 };
        assert_eq!(ring.reclaim(&mut camera, &mut io, IDLE), Ok(None));
        // What was seen stays until the next capture.
        assert_eq!((camera.phase(), camera.containment_loss()), (Phase::SensorReady, Some(loss)));
        io.regs.insert(MMU_STATUS, 0);
        camera.start_receiver(&mut io, RECEIVER).unwrap();
        ring.arm(&mut camera, &mut io, 1).unwrap();
        assert_eq!(camera.containment_loss(), None);
    }
    // A stop finds it too, after the last frame was counted.
    let (mut camera, mut io) = capturing(4);
    let mut irq = MockIrq::new(&io, &[]);
    io.fault_at_halt = true;
    assert_eq!(camera.stop(&mut io, &mut irq, 0), Err(CameraError::MmuFault(MMU_PAGING | MMU_FAULT)));
    assert_eq!(camera.phase(), Phase::Quarantined);
}

#[test]
fn frame_written_between_halt_and_retirement_is_not_clean() {
    for after_failed_reset in [false, true] {
        let mut tables = Tables::new(2);
        let (mut camera, mut io, mut ring) = ring_capturing(&mut tables);
        io.regs.insert(VICAP_INTSTAT, bit(8));
        camera.service(&mut io).unwrap();
        camera.abort(&mut io).unwrap();
        if after_failed_reset {
            io.stuck = Some(CRU_RESET_VI);
            assert!(ring.reclaim(&mut camera, &mut io, IDLE).is_err());
            io.stuck = None;
        }
        io.regs.insert(VICAP_INTSTAT, bit(0));
        assert_eq!(ring.reclaim(&mut camera, &mut io, IDLE), Ok(None));
    }
}

#[test]
fn frame_is_not_clean_after_a_reset_that_hides_the_mmu() {
    // The reset bits that do not take at first. Only without any of the VICAP's can the MMU be checked again.
    for (missing, clean) in [(RESET_VICAP, true), (RESET_CSI_HOST, false), (bit(7), false)] {
        let mut tables = Tables::new(2);
        let (mut camera, mut io, mut ring) = ring_capturing(&mut tables);
        io.regs.insert(VICAP_INTSTAT, bit(8));
        camera.service(&mut io).unwrap();
        camera.abort(&mut io).unwrap();
        (io.stuck, io.stuck_bits) = (Some(CRU_RESET_VI), missing);
        for _ in 0..2 {
            assert!(ring.reclaim(&mut camera, &mut io, IDLE).is_err());
        }
        io.stuck = None;
        assert_eq!(ring.reclaim(&mut camera, &mut io, IDLE).unwrap().is_some(), clean);
    }
}

#[test]
fn ring_that_cannot_arm_leaves_no_page_table_behind() {
    let mut tables = Tables::new(2);
    let mut ring = FrameRing::new(LAYOUT, BUFFERS, tables.memory()).unwrap();
    let (mut camera, mut io) = receiver_ready();
    io.writes.clear();
    assert_eq!(ring.arm(&mut camera, &mut io, 0), Err(CameraError::NoFrames));
    assert!(io.writes.is_empty());

    io.regs.insert(HOST_PHY_STATE, 0);
    assert_eq!(ring.arm(&mut camera, &mut io, 1), Err(CameraError::LanesNotStopped(0)));
    assert!(io.writes.contains(&(MMU_TABLE, DIRECTORY as u32)));
    assert_eq!((camera.phase(), camera.page_table()), (Phase::ReceiverReady, None));
    assert_eq!((io.get(MMU_STATUS), io.get(MMU_TABLE)), (0, 0));

    // Once the buffers belong to the hardware, the table stays.
    io.regs.insert(HOST_PHY_STATE, PHY_STATE_STOPPED);
    io.stuck = Some(VICAP_CTRL1);
    assert!(ring.arm(&mut camera, &mut io, 1).is_err());
    assert_eq!((camera.phase(), camera.page_table()), (Phase::Quarantined, Some(DIRECTORY as u32)));
    assert_eq!((io.get(MMU_STATUS), io.get(MMU_TABLE)), (MMU_PAGING, DIRECTORY as u32));
}

#[test]
fn ring_keeps_its_page_table_until_paging_is_off() {
    let table = DIRECTORY as u32;
    let lost = [(MMU_COMMAND, MMU_CMD_STALL), (MMU_COMMAND, MMU_CMD_PAGING_OFF), (MMU_COMMAND, MMU_CMD_END_STALL), (MMU_TABLE, 0)];
    // Paging comes on with a fault, or the capture is refused once paging runs. Then its end fails too.
    for (register, value, first) in [
        (MMU_STATUS, MMU_FAULT, CameraError::MmuNotReady(MMU_PAGING | MMU_FAULT)),
        (HOST_PHY_STATE, 0, CameraError::LanesNotStopped(0)),
    ] {
        for lost in lost {
            for stop in [false, true] {
                let mut tables = Tables::new(2);
                let mut ring = FrameRing::new(LAYOUT, BUFFERS, tables.memory()).unwrap();
                let (mut camera, mut io) = receiver_ready();
                io.regs.insert(register, value);
                io.lost = Some(lost);
                assert_eq!(ring.arm(&mut camera, &mut io, 1), Err(first));
                assert_eq!((camera.phase(), camera.hardware_buffers()), (Phase::ReceiverReady, None));
                assert_eq!((camera.page_table(), io.get(MMU_TABLE)), (Some(table), table));
                // For as long as the write is lost, so is the next attempt.
                assert!(camera.disable_paging(&mut io).is_err());
                assert_eq!(camera.page_table(), Some(table));

                io.lost = None;
                if stop {
                    camera.stop_receiver(&mut io).unwrap();
                } else {
                    camera.disable_paging(&mut io).unwrap();
                    assert_eq!(io.get(MMU_TABLE), 0);
                }
                assert_eq!((camera.page_table(), io.get(MMU_STATUS) & (MMU_PAGING | MMU_STALLED)), (None, 0));
            }
        }
    }
}

#[test]
fn ring_checks_its_buffers_and_describes_them() {
    let mut tables = Tables::new(2);
    let padded = FrameLayout { stride: 4096, ..LAYOUT };
    let result = FrameRing::new(padded, BUFFERS, tables.memory());
    assert_eq!(result.err(), Some(CameraError::Buffer(BufferError::TooSmall)));

    let ring = FrameRing::new(LAYOUT, BUFFERS, tables.memory()).unwrap();
    for (index, slot) in ring.slots().iter().enumerate() {
        assert_eq!(core::ptr::from_ref(slot) as usize % 64, 0);
        assert_eq!((slot.physical, slot.stride, slot.slot), (BUFFERS[index].start, 3840, index as u8));
        assert_eq!(ring.map().translate(slot.iova), Some(slot.physical));
    }

    // Buffers of another capture stay in quarantine.
    let (mut camera, mut io) = capturing(1);
    camera.abort(&mut io).unwrap();
    let mut ring = ring;
    let result = ring.reclaim(&mut camera, &mut io, RetirementEvidence::DocumentedIdle);
    assert_eq!(result, Err(CameraError::Buffer(BufferError::OtherRing)));
    assert_eq!(camera.phase(), Phase::Quarantined);
}

/// A sensor with invented registers.
struct TestSensor {
    needs: StreamRequirements,
    id: u16,
    fail_start: bool,
    fail_stop: bool,
}

const START: u8 = 1;
const STOP: u8 = 0;

impl TestSensor {
    fn new() -> Self {
        let needs = StreamRequirements { mclk_hz: 27_000_000, receiver: RECEIVER };
        Self { needs, id: GC2093_CHIP_ID, fail_start: false, fail_stop: false }
    }
}

impl SensorControl for TestSensor {
    fn requirements(&self) -> Result<StreamRequirements, CameraError> {
        Ok(self.needs)
    }

    fn probe_id(&mut self, _: &mut impl CameraI2c) -> Result<u16, CameraError> {
        Ok(self.id)
    }

    fn start_stream(&mut self, i2c: &mut impl CameraI2c) -> Result<(), CameraError> {
        i2c.write(GC2093_ADDRESS, &[START]).map_err(CameraError::I2c)?;
        if self.fail_start { Err(CameraError::I2c(I2cError::Nack)) } else { Ok(()) }
    }

    fn stop_stream(&mut self, i2c: &mut impl CameraI2c) -> Result<(), CameraError> {
        i2c.write(GC2093_ADDRESS, &[STOP]).map_err(CameraError::I2c)?;
        if self.fail_stop { Err(CameraError::I2c(I2cError::Timeout)) } else { Ok(()) }
    }
}

#[test]
fn unestablished_or_unfit_sensor_configuration_never_writes() {
    let (mut camera, _) = receiver_ready();
    let mut i2c = gc2093();
    assert_eq!(camera.start_stream(&mut i2c, &mut Gc2093), Err(CameraError::StreamUnknown));
    assert_eq!(Gc2093.probe_id(&mut i2c), Ok(0x2093));
    assert_eq!(Gc2093.stop_stream(&mut i2c), Err(CameraError::StreamUnknown));

    let fit = TestSensor::new().needs;
    let other_rate = ReceiverConfig { lane_mbps: 750, ..RECEIVER };
    for needs in [StreamRequirements { mclk_hz: 24_000_000, ..fit }, StreamRequirements { receiver: other_rate, ..fit }] {
        let mut sensor = TestSensor { needs, ..TestSensor::new() };
        assert_eq!(camera.start_stream(&mut i2c, &mut sensor), Err(CameraError::StreamMismatch(needs)));
    }
    let mut stranger = TestSensor { id: 0x2053, ..TestSensor::new() };
    assert_eq!(camera.start_stream(&mut i2c, &mut stranger), Err(CameraError::WrongChipId(0x2053)));
    let (mut camera, _) = sensor_ready();
    let phase = CameraError::WrongPhase(Phase::SensorReady);
    assert_eq!(camera.start_stream(&mut i2c, &mut TestSensor::new()), Err(phase));
    assert!(i2c.writes.is_empty());
}

#[test]
fn minimal_sensor_writes_its_named_registers_once_and_then_the_stream() {
    let needs = ReceiverConfig { lane_mbps: 594, clock_lane: ClockLane::NonContinuous };
    let (mut camera, mut io) = sensor_ready();
    camera.start_receiver(&mut io, needs).unwrap();
    assert_eq!(io.get(PHY_SETTLE_DATA0), 0x0e);
    let (mut i2c, mut sensor) = (gc2093(), Gc2093Minimal::new(needs));
    sensor.configure(&mut i2c).unwrap();
    let written: BTreeMap<u16, u8> = i2c.writes.iter().map(|write| (u16::from(write[0]) << 8 | u16::from(write[1]), write[2])).collect();
    assert_eq!((written.len(), i2c.writes.len()), (33, 33));
    let expected: BTreeMap<u16, u8> = [
        (0x03f4, 0x36), (0x03f5, 0xc0), (0x03f6, 0x0a), (0x03f7, 0x01), (0x03f8, 0x2c), (0x03f9, 0x10), (0x03fc, 0x8e),
        (0x0003, 0x05), (0x0004, 0x42), (0x0005, 0x04), (0x0006, 0x4c), (0x0041, 0x05), (0x0042, 0x4a), (0x000d, 0x04),
        (0x000e, 0x40), (0x000f, 0x07), (0x0010, 0x8c), (0x0017, 0x80), (0x0190, 0x01), (0x0191, 0x00), (0x0192, 0x02),
        (0x0193, 0x00), (0x0194, 0x03), (0x0195, 0x04), (0x0196, 0x38), (0x0197, 0x07), (0x0198, 0x80), (0x0181, 0x2f),
        (0x0183, 0x09), (0x0187, 0x53), (0x0189, 0x03), (0x018a, 0x1e), (0x018c, 0x10),
    ].into();
    assert_eq!(written, expected);
    i2c.writes.clear();
    camera.start_stream(&mut i2c, &mut sensor).unwrap();
    camera.stop_stream(&mut i2c, &mut sensor).unwrap();
    assert_eq!(i2c.writes, [[0x00, 0x3e, 0x91], [0x00, 0x3e, 0x11]], "not configured twice");
    i2c.writes.clear();
    camera.start_stream(&mut i2c, &mut Gc2093Minimal::new(needs)).unwrap();
    assert_eq!((i2c.writes.len(), i2c.writes[33].as_slice()), (34, &[0x00, 0x3e, 0x91][..]));
}

#[test]
fn sensor_goes_off_while_the_buffers_stay_quarantined() {
    let (mut camera, mut io) = capturing(4);
    camera.start_stream(&mut gc2093(), &mut TestSensor::new()).unwrap();
    assert_eq!(camera.hold_sensor(&mut io), Err(CameraError::WrongPhase(Phase::Capturing)));
    camera.abort(&mut io).unwrap();
    io.regs.extend([(0xfdfe_014c, 0x0003_0003), (0xfdfe_0134, 7)]);
    io.writes.clear();
    camera.hold_sensor(&mut io).unwrap();
    // Nothing but the two pins and the sensor's clock: the DMA stays confined.
    assert_eq!(io.writes, [(GPIO4_DATA_H, 0x0002_0000), (GPIO3_DATA_H, 0x0040_0000), (CRU_GATE_CSI, 0x0100_0100)]);
    assert_eq!((camera.phase(), camera.page_table(), camera.hardware_buffers()), (Phase::Quarantined, Some(TABLE), Some(config(4).buffers)));
    let seen = camera.capture_registers(&mut io).unwrap();
    assert_eq!((seen.frame_numbers, seen.line_counter, seen.mmu_status), (0x0003_0003, 7, MMU_PAGING));
    // Out of reach while the VICAP is in reset.
    io.regs.insert(CRU_RESET_VI, RESET_VICAP);
    assert!(camera.capture_registers(&mut io).is_err());
    io.regs.insert(CRU_RESET_VI, 0);
    camera.retire(&mut io, IDLE).unwrap();
    camera.power_off(&mut io).unwrap();
}

#[test]
fn capture_stops_only_after_the_stream() {
    let (mut camera, mut io) = capturing(4);
    let mut irq = MockIrq::new(&io, &[]);
    let (mut i2c, mut sensor) = (gc2093(), TestSensor::new());
    camera.start_stream(&mut i2c, &mut sensor).unwrap();
    assert_eq!(camera.start_stream(&mut i2c, &mut sensor), Err(CameraError::Streaming));
    sensor.fail_stop = true;
    assert_eq!(camera.stop_stream(&mut i2c, &mut sensor), Err(CameraError::I2c(I2cError::Timeout)));
    assert_eq!(camera.stop(&mut io, &mut irq, 33_333), Err(CameraError::Streaming));
    assert_eq!(camera.phase(), Phase::Capturing);
    sensor.fail_stop = false;
    camera.stop_stream(&mut i2c, &mut sensor).unwrap();
    camera.stop_stream(&mut i2c, &mut sensor).unwrap();
    assert_eq!(i2c.writes, [[START], [STOP], [STOP]]);
    camera.stop(&mut io, &mut irq, 33_333).unwrap();

    // A start that fails is stopped, and the first error is the one reported.
    for fail_stop in [false, true] {
        let (mut camera, mut io) = capturing(4);
        let (mut irq, mut i2c) = (MockIrq::new(&io, &[]), gc2093());
        let mut sensor = TestSensor { fail_start: true, fail_stop, ..TestSensor::new() };
        assert_eq!(camera.start_stream(&mut i2c, &mut sensor), Err(CameraError::I2c(I2cError::Nack)));
        assert_eq!(i2c.writes, [[START], [STOP]]);
        assert_eq!(camera.stop(&mut io, &mut irq, 0).is_ok(), !fail_stop);
    }
}

#[test]
fn streaming_sensor_refuses_every_receiver_change() {
    const STREAMING: CameraError = CameraError::Streaming;
    let refused = |camera: &mut Camera, io: &mut MockIo| {
        let (phase, receiver) = (camera.phase(), camera.receiver);
        io.writes.clear();
        assert_eq!(camera.probe_stop_state(io, RECEIVER), Err(STREAMING));
        assert_eq!(camera.start_receiver(io, RECEIVER), Err(STREAMING));
        assert_eq!(camera.enable_paging(io, TABLE), Err(STREAMING));
        assert_eq!(camera.arm(io, &config(1)), Err(STREAMING));
        assert_eq!(camera.disable_paging(io), Err(STREAMING));
        assert_eq!(camera.stop_receiver(io), Err(STREAMING));
        assert!(io.writes.is_empty());
        assert_eq!((camera.phase(), camera.receiver), (phase, receiver));
    };
    // Gate 2b: the stream runs into the receiver alone, with paging ready for a capture.
    let gate_2b = || {
        let (mut camera, mut io) = receiver_ready();
        camera.enable_paging(&mut io, TABLE).unwrap();
        camera.start_stream(&mut gc2093(), &mut TestSensor::new()).unwrap();
        refused(&mut camera, &mut io);
        (camera, io)
    };
    let (mut camera, mut io) = gate_2b();
    let mut tables = Tables::new(2);
    let mut ring = FrameRing::new(LAYOUT, BUFFERS, tables.memory()).unwrap();
    assert_eq!(ring.arm(&mut camera, &mut io, 1), Err(STREAMING));
    assert!(io.writes.is_empty());
    camera.stop_stream(&mut gc2093(), &mut TestSensor::new()).unwrap();
    camera.stop_receiver(&mut io).unwrap();
    assert_eq!((camera.phase(), camera.receiver), (Phase::SensorReady, None));

    // A sensor that no longer answers is reset by its pin, before the receiver stops. A pin that does not
    // follow leaves the stream running.
    let (mut camera, mut io) = gate_2b();
    io.stuck = Some(GPIO4_DATA_H);
    let error = CameraError::Readback { address: GPIO4_DATA_H, expected: 0, found: PIN_RESET };
    assert_eq!(camera.power_off(&mut io), Err(error));
    refused(&mut camera, &mut io);
    io.stuck = None;
    camera.power_off(&mut io).unwrap();
    assert!(io.position(GPIO4_DATA_H, PIN_RESET << 16) < io.position(HOST_RUN, 0));
    assert_eq!((camera.phase(), camera.streaming, camera.mclk_hz, camera.receiver), (Phase::Off, false, 0, None));
    assert_eq!((io.get(MMU_STATUS), io.get(CRU_RESET_VI)), (0, RESET_RECEIVER));

    // The same out of a capture.
    let (mut camera, mut io) = capturing(4);
    camera.start_stream(&mut gc2093(), &mut TestSensor::new()).unwrap();
    refused(&mut camera, &mut io);
    camera.abort(&mut io).unwrap();
    refused(&mut camera, &mut io);
    camera.retire(&mut io, IDLE).unwrap();
    assert_eq!((camera.phase(), camera.receiver), (Phase::SensorReady, None));
    refused(&mut camera, &mut io);
    camera.power_off(&mut io).unwrap();
    assert_eq!((camera.phase(), camera.streaming, camera.mclk_hz), (Phase::Off, false, 0));
}
