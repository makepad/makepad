//! A control step allocates nothing. The bus here does not either, so every allocation counts.
use duck_ctl::config::{AboveRating, Config, Servo, ServoConfig, ServoMap, Supply, SERVOS, TICK_US};
use duck_ctl::controller::{BodyMount, DuckController, DxlBodyImu, PolicySlot};
use duck_ctl::policy::{Activation, MlpPolicy};
use duck_ctl::wire::{Message, WireMode, STATE_FRAME};
use dxl2::{crc::crc16, imu_to_dxl, packet, xl330, BusConfig, BusPolicy, DxlBus, HalfDuplexSerial, SyncWriteAllowed};
use lsm6dsv16x::Quaternion;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local!(static COUNT: Cell<usize> = const { Cell::new(0) });

struct Counting;

// SAFETY: every call goes to the system allocator unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        COUNT.set(COUNT.get() + 1);
        System.alloc(layout)
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        COUNT.set(COUNT.get() + 1);
        System.alloc_zeroed(layout)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        COUNT.set(COUNT.get() + 1);
        System.realloc(ptr, layout, size)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Servos with the IDs 1 to 15 that are at once where they are told to be, and the body's IMU, level.
struct Servos {
    tables: [[u8; 256]; SERVOS + 1],
    reply: [u8; 1024],
    len: usize,
    read: usize,
}

impl Servos {
    fn new(tenths: u16, shutdown: u8, error: u8) -> Self {
        let mut table = [0; 256];
        let mut set = |addr: u16, data: &[u8]| table[usize::from(addr)..][..data.len()].copy_from_slice(data);
        set(xl330::MODEL_NUMBER, &xl330::MODEL.to_le_bytes());
        set(xl330::OPERATING_MODE, &[3]);
        set(xl330::SECONDARY_ID, &[255]);
        set(xl330::MAX_POSITION_LIMIT, &4095u32.to_le_bytes());
        set(xl330::SHUTDOWN, &[shutdown]);
        set(xl330::HARDWARE_ERROR, &[error]);
        set(xl330::PRESENT_POSITION, &xl330::CENTRE.to_le_bytes());
        set(xl330::PRESENT_VOLTAGE, &tenths.to_le_bytes());
        set(xl330::PRESENT_TEMP, &[30]);
        let mut tables = [table; SERVOS + 1];
        tables[SERVOS] = [0; 256];
        // 1 g along z.
        tables[SERVOS][usize::from(imu_to_dxl::SAMPLE) + 17] = 0x20;
        Self { tables, reply: [0; 1024], len: 0, read: 0 }
    }

    fn index(id: u8) -> usize {
        if id == imu_to_dxl::ID { SERVOS } else { usize::from(id) - 1 }
    }

    fn answer(&mut self, id: u8, parts: [&[u8]; 2]) {
        let error = if self.tables[Self::index(id)][usize::from(xl330::HARDWARE_ERROR)] == 0 { 0 } else { 0x80 };
        let start = self.len;
        let size = parts[0].len() + parts[1].len() + 4;
        for part in [&packet::HEADER[..], &[id], &(size as u16).to_le_bytes(), &[0x55, error], parts[0], parts[1]] {
            self.reply[self.len..][..part.len()].copy_from_slice(part);
            self.len += part.len();
        }
        let crc = crc16(0, &self.reply[start..self.len]).to_le_bytes();
        self.reply[self.len..][..2].copy_from_slice(&crc);
        self.len += 2;
    }

    fn store(&mut self, id: u8, addr: usize, data: &[u8]) {
        let table = &mut self.tables[usize::from(id) - 1];
        table[addr..][..data.len()].copy_from_slice(data);
        if addr == usize::from(xl330::GOAL_POSITION) {
            table[usize::from(xl330::PRESENT_POSITION)..][..4].copy_from_slice(data);
        }
    }
}

impl HalfDuplexSerial for Servos {
    type Error = ();

    fn write_all(&mut self, bytes: &[u8]) -> Result<(), ()> {
        let mut copy = [0; packet::MAX_PACKET];
        let copy = &mut copy[..bytes.len()];
        copy.copy_from_slice(bytes);
        let request = packet::decode(copy).unwrap();
        let (id, p) = (request.id, request.params);
        let word = |at: usize| usize::from(u16::from_le_bytes([p[at], p[at + 1]]));
        match request.instruction {
            0x01 => {
                let table = self.tables[usize::from(id) - 1];
                self.answer(id, [&table[..2], &table[6..7]]);
            }
            0x02 => {
                // Each look finds a new sample.
                let seq = &mut self.tables[SERVOS][usize::from(imu_to_dxl::SAMPLE) + 18];
                *seq = seq.wrapping_add(1);
                let table = self.tables[Self::index(id)];
                self.answer(id, [&table[word(0)..][..word(2)], &[]]);
            }
            0x03 => {
                self.store(id, word(0), &p[2..]);
                self.answer(id, [&[], &[]]);
            }
            0x82 => {
                for &id in &p[4..] {
                    let table = self.tables[usize::from(id) - 1];
                    self.answer(id, [&table[word(0)..][..word(2)], &[]]);
                }
            }
            0x83 => p[4..].chunks_exact(word(2) + 1).for_each(|item| self.store(item[0], word(0), &item[1..])),
            other => panic!("instruction {other:#x}"),
        }
        Ok(())
    }

    fn read_byte_timeout(&mut self, _timeout_us: u32) -> Result<Option<u8>, ()> {
        let byte = self.reply[..self.len].get(self.read).copied();
        self.read += usize::from(byte.is_some());
        Ok(byte)
    }

    fn flush_rx(&mut self) -> Result<(), ()> {
        (self.len, self.read) = (0, 0);
        Ok(())
    }
}

#[test]
fn a_step_allocates_nothing() {
    let place = |servo: Servo| ServoConfig {
        id: servo as u8 + 1,
        reversed: false,
        drive_mode_reversed: false,
        homing_offset: 0,
        zero_steps: xl330::CENTRE,
        min_rad: if servo == Servo::Beak { 0.0 } else { -1.5 },
        max_rad: 1.5,
        max_rad_s: 8.0,
    };
    let sizes = [61, 32, 14];
    let weights = [0; 4 * (61 * 32 + 32 + 32 * 14 + 14)];
    let pack = Config { supply: Supply::Pack2S(AboveRating::accepted_by_operator()), servo_low_v: 6.8, servo_too_low_v: 6.4, servo_too_high_v: 8.4, ..Config::default() };
    let verified = BusPolicy::VerifiedSyncWriteSafe(SyncWriteAllowed::after_bench_check());
    let rated = || Servos::new(50, 0x35, 0);
    let net = MlpPolicy::from_flat(&weights, &sizes, Activation::Elu).unwrap();
    for (servos, policy, config) in [
        (rated(), BusPolicy::SharedBusConservative, Config::default()), (rated(), verified, Config::default()),
        // The pack is above the servos' own limit, and they say so.
        (Servos::new(74, 0x34, 1), BusPolicy::SharedBusConservative, pack),
    ] {
        let bus = DxlBus::new(servos, BusConfig { policy, ..BusConfig::default() });
        let mut duck = DuckController::new(bus, ServoMap::new(Servo::ALL.map(place)).unwrap(), config).unwrap();
        let mut imu = DxlBodyImu::new(BodyMount::after_tilt_check(Quaternion { w: 1.0, x: 0.0, y: 0.0, z: 0.0 }));
        let mut frame = [0; STATE_FRAME];
        let before = COUNT.get();
        duck.load(PolicySlot::Walk, "walk.onnx", &net).unwrap();
        duck.command(0, &Message::Enable).unwrap();
        let mut walked = false;
        // From limp to its pose, balancing, walking and a stop.
        for step in 1..=100 {
            let now_us = step * TICK_US;
            if step > 60 {
                duck.command(now_us, &Message::Drive([0.3, 0.0, 0.0])).unwrap();
            }
            let sample = duck.bus_reader().and_then(|mut bus| imu.poll(&mut bus, now_us).unwrap());
            duck.tick(now_us, sample);
            Message::State(duck.robot_state()).encode_into(&mut frame).unwrap();
            walked |= duck.mode() == WireMode::Walk;
        }
        duck.command(101 * TICK_US, &Message::EStop).unwrap();
        duck.tick(101 * TICK_US, None);
        let allocations = COUNT.get() - before;
        assert_eq!((walked, duck.mode(), allocations), (true, WireMode::EmergencyStop, 0), "{:?}", duck.fault());
    }
}
