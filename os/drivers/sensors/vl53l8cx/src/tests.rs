use crate::*;
use core::num::{NonZeroU16, NonZeroU8, NonZeroUsize};
use std::collections::HashMap;
use std::vec;
use std::vec::Vec;

/// A bus error, with the number of the transaction that failed.
#[derive(Debug, PartialEq, Clone, Copy)]
struct Fault(usize);

#[derive(Debug, PartialEq, Clone)]
enum Op {
    Write([u8; 2], Vec<u8>),
    Read([u8; 2], usize),
    Delay(u32),
}

/// A register file with pages. It panics if data is written to the page select register.
struct Sensor<const MAX: usize> {
    page: u8,
    memory: HashMap<(u8, u16), u8>,
    ops: Vec<Op>,
    /// Transactions that fail, counted from 0 without delays.
    faults: Vec<usize>,
    transactions: usize,
}

impl<const MAX: usize> Sensor<MAX> {
    fn new(id: [u8; 2]) -> Self {
        let memory = HashMap::from([((0, 0), id[0]), ((0, 1), id[1])]);
        Self { page: 2, memory, ops: Vec::new(), faults: Vec::new(), transactions: 0 }
    }

    fn failing(id: [u8; 2], faults: &[usize]) -> Self {
        Self { faults: faults.to_vec(), ..Self::new(id) }
    }

    fn transaction(&mut self) -> Result<(), Fault> {
        let index = self.transactions;
        self.transactions += 1;
        if self.faults.contains(&index) { Err(Fault(index)) } else { Ok(()) }
    }

    fn bytes(&self, page: u8, addr: u16, len: u16) -> Vec<u8> {
        (addr..addr + len).map(|at| self.memory.get(&(page, at)).copied().unwrap_or(0)).collect()
    }
}

impl<const MAX: usize> TofSpi for Sensor<MAX> {
    type Error = Fault;
    const MAX_DATA: usize = MAX;

    fn write(&mut self, header: [u8; 2], data: &[u8]) -> Result<(), Fault> {
        self.ops.push(Op::Write(header, data.to_vec()));
        assert!(!data.is_empty() && data.len() <= MAX);
        let header = u16::from_be_bytes(header);
        assert!(header & 0x8000 != 0, "a write has bit 15 set");
        self.transaction()?;
        let addr = header & 0x7fff;
        if addr == PAGE_SELECT {
            assert_eq!(data.len(), 1);
            self.page = data[0];
            return Ok(());
        }
        for (at, &byte) in (addr..).zip(data) {
            assert!(at < PAGE_SELECT, "data on the page select register");
            self.memory.insert((self.page, at), byte);
        }
        Ok(())
    }

    fn read(&mut self, header: [u8; 2], data: &mut [u8]) -> Result<[u8; 2], Fault> {
        self.ops.push(Op::Read(header, data.len()));
        assert!(!data.is_empty() && data.len() <= MAX);
        let addr = u16::from_be_bytes(header);
        assert!(addr & 0x8000 == 0, "a read has bit 15 clear");
        self.transaction()?;
        for (at, byte) in (addr..).zip(data) {
            *byte = if at == PAGE_SELECT { self.page } else { self.memory.get(&(self.page, at)).copied().unwrap_or(0) };
        }
        Ok(header)
    }

    fn delay_us(&mut self, us: u32) {
        self.ops.push(Op::Delay(us));
    }
}

fn select(page: u8) -> Op {
    Op::Write([0xff, 0xff], vec![page])
}

/// A probed sensor with an empty log.
fn device<const MAX: usize>() -> Vl53l8cx<Sensor<MAX>> {
    let Ok(VerifiedVl53l8cx { mut device, .. }) = probe_id(Sensor::new(VL53L8CX_ID)) else { panic!("not verified") };
    device.bus.ops.clear();
    device.bus.transactions = 0;
    device
}

fn rejected<const MAX: usize>(sensor: Sensor<MAX>) -> RejectedProbe<Sensor<MAX>> {
    match probe_id(sensor) {
        Ok(_) => panic!("verified"),
        Err(rejected) => rejected,
    }
}

#[test]
fn probe_sends_the_documented_bytes_and_restores_the_page() {
    let Ok(found) = probe_id(Sensor::<64>::new(VL53L8CX_ID)) else { panic!("not verified") };
    assert_eq!(found.restore_error, None);
    assert_eq!(found.trace.page, Some(Reading { echo: [0x7f, 0xff], data: [2] }));
    assert_eq!(found.trace.id, Some(Reading { echo: [0, 0], data: VL53L8CX_ID }));
    let bus = found.device.release();
    assert_eq!(bus.ops, [Op::Read([0x7f, 0xff], 1), select(0), Op::Read([0, 0], 2), select(2)]);
    assert_eq!(bus.page, 2);
}

#[test]
fn probe_needs_two_bytes_in_one_transaction() {
    let one = rejected(Sensor::<1>::new(VL53L8CX_ID));
    assert_eq!(one.error, ProbeError::TransferTooShort);
    assert!(one.bus.ops.is_empty());
    assert!(probe_id(Sensor::<2>::new(VL53L8CX_ID)).is_ok());
}

#[test]
fn probe_keeps_every_error() {
    // Transactions: 0 reads the page, 1 selects page 0, 2 reads the ID, 3 restores the page.
    let cases: [(&[usize], ProbeError<Fault>, Option<Fault>, usize); 5] = [
        (&[0], ProbeError::ReadPage(Fault(0)), None, 1),
        (&[1], ProbeError::SelectPage(Fault(1)), None, 3),
        (&[1, 2], ProbeError::SelectPage(Fault(1)), Some(Fault(2)), 3),
        (&[2], ProbeError::ReadId(Fault(2)), None, 4),
        (&[2, 3], ProbeError::ReadId(Fault(2)), Some(Fault(3)), 4),
    ];
    for (faults, error, restore_error, sent) in cases {
        let result = rejected(Sensor::<64>::failing(VL53L8CX_ID, faults));
        assert_eq!((result.error, result.restore_error), (error, restore_error), "{faults:?}");
        assert_eq!(result.bus.ops.len(), sent, "{faults:?}");
        assert_eq!(result.trace.page.is_some(), faults != [0]);
        // The last thing sent restores the page, unless nothing was written.
        assert!(sent == 1 || result.bus.ops.last() == Some(&select(2)));
    }

    // The chip is known although the page is not.
    let Ok(found) = probe_id(Sensor::<64>::failing(VL53L8CX_ID, &[3])) else { panic!("not verified") };
    assert_eq!(found.restore_error, Some(Fault(3)));
}

#[test]
fn other_chips_give_no_device_to_upload_to() {
    let cases = [
        (VL53L5CX_ID, ProbeError::NotSpiCapable),
        ([0, 0], ProbeError::UnknownId([0, 0])),
        ([0xff, 0xff], ProbeError::UnknownId([0xff, 0xff])),
        ([0xf0, 0x0d], ProbeError::UnknownId([0xf0, 0x0d])),
        ([0x0c, 0xf0], ProbeError::UnknownId([0x0c, 0xf0])),
    ];
    for (id, error) in cases {
        let result = rejected(Sensor::<64>::new(id));
        assert_eq!(result.error, error);
        assert_eq!(result.trace.id.map(|read| read.data), Some(id));
        assert_eq!(result.bus.ops.len(), 4);
    }
    let both = rejected(Sensor::<64>::failing(VL53L5CX_ID, &[3]));
    assert_eq!((both.error, both.restore_error), (ProbeError::NotSpiCapable, Some(Fault(3))));
}

#[test]
fn a_lent_bus_comes_back_after_a_failed_probe() {
    let mut sensor = Sensor::<64>::failing(VL53L8CX_ID, &[2]);
    let Err(failed) = probe_id(&mut sensor) else { panic!("verified") };
    let Ok(mut found) = probe_id(failed.bus) else { panic!("not verified") };
    found.device.write(1, 0x10, &[7]).unwrap();
    drop(found);
    assert_eq!(sensor.bytes(1, 0x10, 1), [7]);
}

#[test]
fn transfers_are_split_with_a_new_header_for_each_part() {
    let mut device = device::<3>();
    device.write(1, 0x12fe, &[1, 2, 3, 4, 5, 6, 7]).unwrap();
    let mut back = [0; 7];
    device.read(1, 0x12fe, &mut back).unwrap();
    assert_eq!(back, [1, 2, 3, 4, 5, 6, 7]);
    assert_eq!(
        device.bus.ops,
        [
            select(1),
            Op::Write([0x92, 0xfe], vec![1, 2, 3]),
            Op::Write([0x93, 0x01], vec![4, 5, 6]),
            Op::Write([0x93, 0x04], vec![7]),
            select(1),
            Op::Read([0x12, 0xfe], 3),
            Op::Read([0x13, 0x01], 3),
            Op::Read([0x13, 0x04], 1),
        ]
    );
}

#[test]
fn a_bus_without_a_limit_gets_one_transaction() {
    let mut device = device::<{ usize::MAX }>();
    device.write(0, 0, &vec![5; 0x7fff]).unwrap();
    let mut page = vec![0; PAGE_SIZE];
    device.read(0, 0, &mut page).unwrap();
    assert_eq!(device.bus.ops.len(), 4);
    assert!(page[..0x7fff].iter().all(|&byte| byte == 5));
}

#[test]
fn data_never_lands_on_the_page_select_register() {
    fn refused<const MAX: usize>() {
        let mut device = device::<MAX>();
        // With parts of 3 bytes, the last of these starts exactly at 0x7fff.
        for (addr, len) in [(0x7000, 0x1000), (0x7ffc, 4), (0x7ffe, 2), (0x7fff, 1), (0, PAGE_SIZE)] {
            assert_eq!(device.write(0, addr, &vec![1; len]), Err(TofError::WritesPageSelect), "{addr:#x} {len}");
        }
        for (addr, len) in [(0x7fff, 2), (0x7000, 0x1001), (0x8000, 0), (0xffff, 1), (0, PAGE_SIZE + 1)] {
            assert_eq!(device.write(0, addr, &vec![1; len]), Err(TofError::OutOfPage), "{addr:#x} {len}");
            assert_eq!(device.read(0, addr, &mut vec![1; len]), Err(TofError::OutOfPage), "{addr:#x} {len}");
        }
        device.write(0, 0x10, &[]).unwrap();
        device.read(0, 0x10, &mut []).unwrap();
        assert!(device.bus.ops.is_empty());
        // One byte less is fine.
        device.write(0, 0x7000, &vec![1; 0xfff]).unwrap();
    }
    refused::<3>();
    refused::<4096>();
    refused::<{ usize::MAX }>();
}

#[test]
fn a_failed_page_select_or_part_stops_the_transfer() {
    for fault in 0..3 {
        let mut device = device::<3>();
        device.bus.faults = vec![fault];
        assert_eq!(device.write(1, 0, &[1; 6]), Err(TofError::Bus(Fault(fault))));
        assert_eq!(device.bus.ops.len(), fault + 1);
    }
}

fn layout(first_page: u8, page_len: u16) -> FirmwareLayout {
    FirmwareLayout { first_page, page_len: NonZeroU16::new(page_len).unwrap() }
}

fn plan(bytes: &[u8], first_page: u8, page_len: u16) -> Result<FirmwarePlan<'_>, FirmwareError> {
    FirmwarePlan::new(FirmwareImage::new(bytes)?, layout(first_page, page_len))
}

#[test]
fn firmware_is_checked_before_a_bus_is_involved() {
    let big = vec![0; firmware::MAX_FIRMWARE + 1];
    let error = |len: usize, first_page, page_len| plan(&big[..len], first_page, page_len).err();
    assert_eq!(error(0, 0, 0x1000), Some(FirmwareError::Empty));
    assert_eq!(error(firmware::MAX_FIRMWARE + 1, 0, 0x7fff), Some(FirmwareError::TooLong));
    assert_eq!(error(firmware::MAX_FIRMWARE, 0, 0x7fff), None);
    assert_eq!(error(1, 0, 0x8001), Some(FirmwareError::PageTooLong));
    assert_eq!(error(0x2000, 254, 0x1000), None);
    assert_eq!(error(0x2001, 254, 0x1000), Some(FirmwareError::PageOutOfRange));
    assert_eq!(error(1, 255, 0x1000), None);
    // Whole pages: the last 4 KiB step of the first page would reach 0x7000..=0x7fff.
    assert_eq!(error(0x7fff, 0, 0x8000), None);
    assert_eq!(error(0x8000, 0, 0x8000), Some(FirmwareError::WritesPageSelect));
    assert_eq!(error(84 * 1024, 0, 0x8000), Some(FirmwareError::WritesPageSelect));
}

#[test]
fn firmware_steps_of_4_kib_stop_short_of_the_page_select_register() {
    let bytes: Vec<u8> = (0..0x7fff + 5).map(|at| (at % 251) as u8).collect();
    // The mock panics if a part of 3 bytes touches 0x7fff.
    let mut loader = FirmwareLoader::new(device::<3>(), plan(&bytes, 9, 0x7fff).unwrap());
    let step = NonZeroUsize::new(0x1000).unwrap();
    for _ in 0..7 {
        assert_eq!(loader.step(step), Ok(false));
    }
    assert_eq!(loader.written(), 0x7000);
    assert_eq!(loader.step(step), Ok(false));
    assert_eq!(loader.written(), 0x7fff);
    assert_eq!(loader.step(step), Ok(true));
    assert!(loader.is_done());
    let bus = loader.into_device().release();
    assert_eq!(bus.bytes(9, 0, 0x7fff), bytes[..0x7fff]);
    assert_eq!(bus.bytes(10, 0, 5), bytes[0x7fff..]);
}

#[test]
fn a_failed_firmware_step_is_repeated() {
    let bytes: Vec<u8> = (1..=10).collect();
    let mut loader = FirmwareLoader::new(device::<2>(), plan(&bytes, 1, 6).unwrap());
    let step = NonZeroUsize::new(4).unwrap();
    assert_eq!(loader.step(step), Ok(false));
    // The first step was three transactions. Fail the next page select, then the data after it.
    loader.device.bus.faults = vec![3, 5];
    assert_eq!((loader.step(step), loader.written()), (Err(TofError::Bus(Fault(3))), 4));
    assert_eq!((loader.step(step), loader.written()), (Err(TofError::Bus(Fault(5))), 4));
    loader.device.bus.ops.clear();
    // Up to the end of the page only.
    assert_eq!((loader.step(step), loader.written()), (Ok(false), 6));
    assert_eq!(loader.device.bus.ops, [select(1), Op::Write([0x80, 4], vec![5, 6])]);
    assert_eq!((loader.step(NonZeroUsize::MAX), loader.written()), (Ok(true), 10));
    loader.device.bus.ops.clear();
    assert_eq!(loader.step(step), Ok(true));
    assert!(loader.device.bus.ops.is_empty());
    assert_eq!(loader.device.bus.bytes(2, 0, 4), [7, 8, 9, 10]);
}

fn codec(id: (u8, u8), len: (u8, u8), unit: u8) -> Result<DciCodec, DciError> {
    DciCodec::new(BitField::new(id.0, id.1)?, BitField::new(len.0, len.1)?, NonZeroU8::new(unit).unwrap())
}

#[test]
fn header_fields_must_fit_and_not_overlap() {
    for (shift, width) in [(0, 0), (0, 33), (32, 1), (1, 32), (255, 255), (31, 2)] {
        assert_eq!(BitField::new(shift, width), Err(DciError::BadField));
    }
    assert!(BitField::new(0, 32).is_ok() && BitField::new(31, 1).is_ok());
    assert!(codec((0, 16), (16, 16), 1).is_ok());
    assert!(matches!(codec((0, 17), (16, 16), 1), Err(DciError::FieldsOverlap)));
    assert!(matches!(codec((8, 4), (0, 32), 1), Err(DciError::FieldsOverlap)));
}

#[test]
fn blocks_survive_the_codec() {
    // A made-up layout: length in bits 0 to 7 by 4 bytes, ID in bits 12 to 27.
    let codec = codec((12, 16), (0, 8), 4).unwrap();
    let block = Block { id: 0xabcd, other: 0x5000_0300, payload: &[1, 2, 3, 4, 5, 6, 7, 8] };
    let mut scratch = [0xee; 16];
    let wire = codec.encode(&block, &mut scratch).unwrap();
    assert_eq!(wire, [0x02, 0xd3, 0xbc, 0x5a, 1, 2, 3, 4, 5, 6, 7, 8]);
    assert_eq!(codec.decode(&scratch), Ok((block, &[0xee; 4][..])));

    let empty = Block { id: 0, other: 0, payload: &[] };
    assert_eq!(codec.encode(&empty, &mut scratch).unwrap(), [0; 4]);
    assert_eq!(codec.decode(&[0; 4]), Ok((empty, &[][..])));
}

#[test]
fn bad_blocks_are_refused() {
    let codec = codec((12, 16), (0, 2), 4).unwrap();
    let encode = |id, other, payload: &[u8], room: usize| {
        codec.encode(&Block { id, other, payload }, &mut [0; 32][..room]).map(<[u8]>::len)
    };
    assert_eq!(encode(1, 0, &[0; 12], 16), Ok(16));
    assert_eq!(encode(1, 0, &[0; 12], 15), Err(DciError::ScratchTooSmall));
    assert_eq!(encode(1, 0, &[0; 16], 32), Err(DciError::ValueTooWide));
    assert_eq!(encode(0x1_0000, 0, &[], 32), Err(DciError::ValueTooWide));
    assert_eq!(encode(1, 1, &[], 32), Err(DciError::ValueTooWide));
    assert_eq!(encode(1, 0, &[0; 3], 32), Err(DciError::PartialUnit));

    assert_eq!(codec.decode(&[0; 3]), Err(DciError::Truncated));
    assert_eq!(codec.decode(&[1, 0, 0, 0, 9, 9, 9]), Err(DciError::Truncated));
    // The longest length there is: 2^31 - 1 units of 255 bytes.
    let long = self::codec((31, 1), (0, 31), 255).unwrap();
    assert_eq!(long.decode(&[0xff; 64]), Err(DciError::Truncated));
}

fn frame_layout(dist_offset: usize, status_offset: usize, units: u16, word: WordFormat) -> FrameLayout {
    FrameLayout { dist_offset, status_offset, units_per_mm: NonZeroU16::new(units).unwrap(), word }
}

/// Parses a result that has `bytes` in every zone, all with status 5.
fn parse_word(bytes: [u8; 2], units: u16, word: WordFormat) -> (u16, u8) {
    let mut raw = [5; 192];
    raw[..128].as_chunks_mut::<2>().0.fill(bytes);
    let mut frame = TofFrame::EMPTY;
    FrameParser::new(frame_layout(0, 128, units, word)).unwrap().parse_into(&raw, 0, &mut frame).unwrap();
    assert!(frame.dist_mm.iter().all(|&mm| mm == frame.dist_mm[0]));
    (frame.dist_mm[63], frame.status[63])
}

#[test]
fn every_word_format_is_decoded() {
    use WordFormat::*;
    for (word, expected) in [(U16Le, 0x0201), (U16Be, 0x0102), (I16Le, 0x0201), (I16Be, 0x0102)] {
        assert_eq!(parse_word([0x01, 0x02], 1, word), (expected, 5), "{word:?}");
    }
    assert_eq!(parse_word([0xfe, 0xff], 1, U16Le), (0xfffe, 5));
    assert_eq!(parse_word([0xff, 0xfe], 1, U16Be), (0xfffe, 5));
    // Below zero, so no distance.
    assert_eq!(parse_word([0xfe, 0xff], 1, I16Le), (0, 255));
    assert_eq!(parse_word([0xff, 0xfe], 1, I16Be), (0, 255));
    assert_eq!(parse_word([0x00, 0x80], 1, I16Le), (0, 255));
    assert_eq!(parse_word([0xff, 0x7f], 1, I16Le), (0x7fff, 5));
    // Zero is not below zero.
    assert_eq!(parse_word([0, 0], 1, I16Le), (0, 5));
}

#[test]
fn distances_are_scaled_to_the_nearest_millimetre() {
    let mm = |raw: u16, units| parse_word(raw.to_le_bytes(), units, WordFormat::U16Le).0;
    assert_eq!([mm(4001, 4), mm(4002, 4), mm(4003, 4), mm(1, 4)], [1000, 1001, 1001, 0]);
    assert_eq!([mm(u16::MAX, 1), mm(u16::MAX, 2), mm(u16::MAX, u16::MAX)], [u16::MAX, 0x8000, 1]);
}

#[test]
fn frame_layouts_are_checked() {
    let error = |dist, status| FrameParser::new(frame_layout(dist, status, 1, WordFormat::U16Le)).err();
    assert_eq!([error(0, 128), error(64, 0), error(1000, 3)], [None; 3]);
    for (dist, status) in [(0, 127), (0, 0), (63, 0), (10, 74)] {
        assert_eq!(error(dist, status), Some(FrameError::ArraysOverlap));
    }
    assert_eq!(error(usize::MAX - 127, 0), Some(FrameError::OffsetOverflow));
    assert_eq!(error(0, usize::MAX), Some(FrameError::OffsetOverflow));
    assert_eq!(error(usize::MAX - 128, 0), None);
}

#[test]
fn frames_come_from_their_offsets_and_short_ones_change_nothing() {
    let mut raw = [0xaa; 210];
    for zone in 0..64u8 {
        raw[3 + usize::from(zone)] = zone;
        raw[80 + 2 * usize::from(zone)..][..2].copy_from_slice(&(u16::from(zone) * 300).to_le_bytes());
    }
    let parser = FrameParser::new(frame_layout(80, 3, 1, WordFormat::U16Le)).unwrap();
    let mut frame = TofFrame::EMPTY;
    assert_eq!(parser.parse_into(&raw[..207], 77, &mut frame), Err(FrameError::TooShort));
    assert_eq!(parser.parse_into(&[], 77, &mut frame), Err(FrameError::TooShort));
    assert_eq!(frame, TofFrame::EMPTY);
    parser.parse_into(&raw[..208], 77, &mut frame).unwrap();
    for zone in 0..64 {
        assert_eq!((frame.dist_mm[zone], frame.status[zone]), (zone as u16 * 300, zone as u8));
    }
    assert_eq!(frame.timestamp_us, 77);
}

#[test]
fn every_status_code_has_its_validity() {
    for status in 0..=255 {
        let expected = match status {
            5 => ZoneValidity::Full,
            6 | 9 => ZoneValidity::Half,
            4 | 10 | 12 | 13 => ZoneValidity::Low,
            _ => ZoneValidity::Invalid,
        };
        assert_eq!(ZoneValidity::from_status(status), expected, "{status}");
    }
    let order = [ZoneValidity::Invalid, ZoneValidity::Low, ZoneValidity::Half, ZoneValidity::Full];
    assert!(order.is_sorted_by(|a, b| a < b));
}

fn frame_with(zones: &[(usize, u16, u8)]) -> TofFrame {
    let mut frame = TofFrame::EMPTY;
    for &(zone, mm, status) in zones {
        frame.dist_mm[zone] = mm;
        frame.status[zone] = status;
    }
    frame
}

#[test]
fn the_nearest_distance_respects_the_floor() {
    let frame = frame_with(&[(0, 50, 255), (7, 100, 4), (20, 200, 9), (63, 300, 5)]);
    let floors = [ZoneValidity::Invalid, ZoneValidity::Low, ZoneValidity::Half, ZoneValidity::Full];
    assert_eq!(floors.map(|floor| frame.min_valid_mm(floor)), [Some(100), Some(100), Some(200), Some(300)]);
    assert_eq!(TofFrame::EMPTY.min_valid_mm(ZoneValidity::Invalid), None);
    assert_eq!(frame.distance_mm(64, ZoneValidity::Low), None);
}

#[test]
fn the_centre_median_uses_only_the_middle_zones() {
    let median = |zones: &[(usize, u16, u8)]| frame_with(zones).center_4x4_median_mm(ZoneValidity::Half);
    assert_eq!(median(&[]), None);
    // All around the middle, and one zone in it without a distance.
    assert_eq!(median(&[(17, 1, 5), (22, 1, 5), (10, 1, 5), (50, 1, 5), (18, 1, 255), (19, 1, 4)]), None);
    assert_eq!(median(&[(18, 900, 5), (45, 100, 5), (27, 500, 6)]), Some(500));
    assert_eq!(median(&[(18, 900, 5), (45, 100, 5)]), Some(100));
    let mut all = TofFrame { status: [5; 64], ..TofFrame::EMPTY };
    for zone in 0..64 {
        all.dist_mm[zone] = 1000 - zone as u16;
    }
    // The middle zones are 18 to 21, 26 to 29, 34 to 37 and 42 to 45.
    assert_eq!(all.center_4x4_median_mm(ZoneValidity::Full), Some(1000 - 34));
}

#[test]
fn points_follow_the_field_of_view() {
    let frame = TofFrame { dist_mm: [2000; 64], status: [5; 64], timestamp_us: 0 };
    for zone in 0..64 {
        let angle = |index: usize| ((index as f64 - 3.5) * 5.625).to_radians().tan();
        let (right, down) = (angle(zone % 8), angle(zone / 8));
        let ray = 2.0 / (1.0 + right * right + down * down).sqrt();
        for (axis, ahead) in [(RangeAxis::Forward, 2.0), (RangeAxis::Ray, ray)] {
            let point = frame.point_m(zone, axis).unwrap();
            for (got, want) in point.into_iter().zip([ahead * right, ahead * down, ahead]) {
                assert!((f64::from(got) - want).abs() < 1e-6, "{zone} {axis:?}: {got} {want}");
            }
        }
    }
    // Zone 0 is at the top left. In a corner the two readings of a distance differ by 12 %.
    let [x, y, z] = frame.point_m(0, RangeAxis::Ray).unwrap();
    assert!(x < 0.0 && y < 0.0 && (2.0 / z - 1.12).abs() < 0.005);
    assert_eq!(frame.point_m(64, RangeAxis::Ray), None);
    assert_eq!(TofFrame::EMPTY.point_m(0, RangeAxis::Ray), None);
    assert!(frame_with(&[(5, 1000, 13)]).point_m(5, RangeAxis::Forward).is_some());
}

#[test]
fn waiting_asks_at_once_and_then_a_bounded_number_of_times() {
    let wait = |polls, ready_at| {
        let mut device = device::<64>();
        let mut asked = 0;
        let result = device.wait_ready(NonZeroU32::new(polls).unwrap(), 500, |_| {
            asked += 1;
            Ok(asked == ready_at)
        });
        assert!(device.bus.ops.iter().all(|op| *op == Op::Delay(500)));
        (result, asked, device.bus.ops.len())
    };
    // An edge latched before the wait costs no delay.
    assert_eq!(wait(1, 1), (Ok(()), 1, 0));
    assert_eq!(wait(4, 3), (Ok(()), 3, 2));
    assert_eq!(wait(4, 4), (Ok(()), 4, 3));
    assert_eq!(wait(4, 5), (Err(TofError::Timeout), 4, 3));

    let mut device = device::<64>();
    device.bus.faults = vec![0];
    let mut status = [0];
    let result = device.wait_ready(NonZeroU32::MIN, 500, |device| device.read(0, 0x10, &mut status).map(|()| status[0] != 0));
    assert_eq!(result, Err(TofError::Bus(Fault(0))));
}
