//! Nothing in the driver allocates: probe, upload, messages, frames, points and waiting.
#[path = "../../../../../platform/src/test_alloc.rs"]
mod test_alloc;

use std::num::{NonZeroU16, NonZeroU32, NonZeroU8, NonZeroUsize};
use vl53l8cx::*;

/// Registers on two pages. Fails one transaction, counted down by `fail_in`.
struct Sensor {
    page: u8,
    memory: [[u8; PAGE_SIZE]; 2],
    fail_in: Option<u32>,
}

impl Sensor {
    fn new(id: [u8; 2]) -> Self {
        let mut memory = [[0; PAGE_SIZE]; 2];
        memory[0][..2].copy_from_slice(&id);
        Self { page: 0, memory, fail_in: None }
    }

    fn transaction(&mut self) -> Result<(), ()> {
        let failed = self.fail_in == Some(0);
        self.fail_in = self.fail_in.and_then(|left| left.checked_sub(1));
        if failed { Err(()) } else { Ok(()) }
    }
}

impl TofSpi for Sensor {
    type Error = ();
    const MAX_DATA: usize = 64;

    fn write(&mut self, header: [u8; 2], data: &[u8]) -> Result<(), ()> {
        self.transaction()?;
        let addr = u16::from_be_bytes(header) & 0x7fff;
        if addr == PAGE_SELECT {
            self.page = data[0];
        } else {
            self.memory[usize::from(self.page)][usize::from(addr)..][..data.len()].copy_from_slice(data);
        }
        Ok(())
    }

    fn read(&mut self, header: [u8; 2], data: &mut [u8]) -> Result<[u8; 2], ()> {
        self.transaction()?;
        let addr = u16::from_be_bytes(header);
        data.copy_from_slice(&self.memory[usize::from(self.page)][usize::from(addr)..][..data.len()]);
        Ok(header)
    }

    fn delay_us(&mut self, _us: u32) {}
}

#[test]
fn the_driver_does_not_allocate() {
    // The counter itself works.
    assert_eq!(test_alloc::measured(|| drop(std::hint::black_box(Box::new(1u8)))), 1);

    let firmware = [0x5a; 9000];
    let mut sensor = Sensor::new(VL53L8CX_ID);
    let mut wrong = Sensor::new(VL53L5CX_ID);
    let mut raw = [5; 192];
    raw[..128].as_chunks_mut::<2>().0.fill(1200u16.to_be_bytes());
    let mut frame = TofFrame::EMPTY;

    let count = test_alloc::measured(|| {
        assert!(matches!(probe_id(&mut wrong), Err(RejectedProbe { error: ProbeError::NotSpiCapable, .. })));
        sensor.fail_in = Some(2);
        let Err(RejectedProbe { bus, error: ProbeError::ReadId(()), .. }) = probe_id(&mut sensor) else { panic!() };
        let Ok(VerifiedVl53l8cx { device, .. }) = probe_id(bus) else { panic!() };

        let image = FirmwareImage::new(&firmware).unwrap();
        assert!(FirmwareImage::new(&[]).is_err());
        let layout = FirmwareLayout { first_page: 0, page_len: NonZeroU16::new(0x2000).unwrap() };
        let mut loader = FirmwareLoader::new(device, FirmwarePlan::new(image, layout).unwrap());
        while !loader.step(NonZeroUsize::new(1000).unwrap()).unwrap() {}
        let mut device = loader.into_device();

        let (id, len) = (BitField::new(16, 8).unwrap(), BitField::new(0, 8).unwrap());
        let codec = DciCodec::new(id, len, NonZeroU8::MIN).unwrap();
        let mut scratch = [0; 64];
        let block = Block { id: 7, other: 0, payload: &[1, 2, 3] };
        let wire = codec.encode(&block, &mut scratch).unwrap();
        device.write(1, 0x100, wire).unwrap();
        let mut back = [0; 7];
        device.read(1, 0x100, &mut back).unwrap();
        assert!(codec.decode(&back) == Ok((block, &[])));
        assert!(codec.decode(&back[..5]).is_err());

        let mut polls = 0;
        let mut ready_at = |at| {
            device.wait_ready(NonZeroU32::new(3).unwrap(), 10, |_| {
                polls += 1;
                Ok(polls == at)
            })
        };
        assert!(ready_at(2).is_ok());
        assert!(ready_at(0) == Err(TofError::Timeout));

        let units_per_mm = NonZeroU16::new(4).unwrap();
        let layout = FrameLayout { dist_offset: 0, status_offset: 128, units_per_mm, word: WordFormat::I16Be };
        let parser = FrameParser::new(layout).unwrap();
        parser.parse_into(&raw, 1, &mut frame).unwrap();
        assert!(parser.parse_into(&raw[1..], 1, &mut frame).is_err());
        assert!(frame.min_valid_mm(ZoneValidity::Full) == Some(300));
        assert!(frame.center_4x4_median_mm(ZoneValidity::Low) == Some(300));
        for zone in 0..64 {
            assert!(frame.point_m(zone, RangeAxis::Ray).is_some() && frame.point_m(zone, RangeAxis::Forward).is_some());
        }
    });
    assert_eq!(count, 0);
}
