//! A host at the end of a simulated cable drives fifteen simulated servos through both cores.
use duck_ctl::config::{AboveRating, Config, Servo, ServoConfig, ServoMap, Supply, SERVOS, TICK_US};
use duck_ctl::wire::{kind, Message, RobotState, SkillRequest, WireMode};
use duck_ctl::{BodyMount, DxlBodyImu, ImuSample, PolicyError, PolicySlot};
use ::face_reflex::{FaceBox, Faces};
use dxl2::{crc::crc16, imu_to_dxl, packet, xl330, BusConfig, BusPolicy, BusReader, DxlBus, HalfDuplexSerial, SyncWriteAllowed};
use lsm6dsv16x::Quaternion;
use makepad_os_core::net_proto::{self as net, build_arp, build_icmp, build_udp, parse_frame, Endpoint, Packet};
use microduck_runtime::fragment::{self, Reassembler};
use microduck_runtime::*;
use rk3566_audio::{PcmRing, FRAME_SAMPLES};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::{Cell, RefCell};
use usb_dwc3_gadget::Error;

thread_local!(static COUNT: Cell<usize> = const { Cell::new(0) });

struct Counting;

// SAFETY: every call goes to the system allocator unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        COUNT.set(COUNT.get() + 1);
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

// ---- Servos ----

/// Servos with the IDs 1 to 15 that are at once where they are told to be, and the body's IMU.
struct Servos {
    tables: [[u8; 256]; SERVOS],
    reply: [u8; 1024],
    len: usize,
    read: usize,
    /// How often any torque was turned on, and off.
    torque_on: usize,
    torque_off: usize,
    /// The IMU's sample without its count, which goes up 120 times a second unless it is stuck.
    imu: [u8; 18],
    imu_stuck: Option<u16>,
    imu_reads: usize,
    /// The first one keeps its torque.
    stuck: bool,
    /// How often each instruction was sent.
    instructions: [usize; 256],
    /// The line's clock: each byte, either way, takes 10 us at 1 Mbaud.
    now_us: u64,
    /// When the last servo that was told to drop its torque had answered.
    off_us: u64,
}

impl Servos {
    fn new() -> Self {
        let mut table = [0; 256];
        let mut set = |addr: u16, data: &[u8]| table[usize::from(addr)..][..data.len()].copy_from_slice(data);
        set(xl330::MODEL_NUMBER, &xl330::MODEL.to_le_bytes());
        set(xl330::OPERATING_MODE, &[3]);
        set(xl330::SECONDARY_ID, &[255]);
        set(xl330::MAX_POSITION_LIMIT, &4095u32.to_le_bytes());
        set(xl330::SHUTDOWN, &[53]);
        set(xl330::PRESENT_POSITION, &xl330::CENTRE.to_le_bytes());
        set(xl330::PRESENT_VOLTAGE, &50u16.to_le_bytes());
        Self { tables: core::array::from_fn(|i| {
            let mut table = table;
            table[usize::from(xl330::PRESENT_TEMP)] = 30 + i as u8;
            table
        }), reply: [0; 1024], len: 0, read: 0, torque_on: 0, torque_off: 0, imu: LEVEL, imu_stuck: None, imu_reads: 0, stuck: false, instructions: [0; 256], now_us: 0, off_us: 0 }
    }

    fn volts(&mut self, tenths: u16) {
        self.tables.iter_mut().for_each(|t| t[usize::from(xl330::PRESENT_VOLTAGE)..][..2].copy_from_slice(&tenths.to_le_bytes()));
    }

    /// As the robot's are on its pack: the supply is above their own limit, and no reason to shut down.
    fn on_a_pack(&mut self) {
        self.volts(75);
        for table in &mut self.tables {
            table[usize::from(xl330::SHUTDOWN)] = 0x34;
            table[usize::from(xl330::HARDWARE_ERROR)] = 0x01;
        }
    }

    fn pushing(&self) -> usize {
        self.tables.iter().filter(|t| t[usize::from(xl330::TORQUE_ENABLE)] != 0).count()
    }

    fn answer(&mut self, id: u8, parts: [&[u8]; 2]) {
        let start = self.len;
        let error = self.tables.get(usize::from(id) - 1).map_or(0, |table| u8::from(table[usize::from(xl330::HARDWARE_ERROR)] != 0) << 7);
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
        if addr == usize::from(xl330::TORQUE_ENABLE) {
            *if data[0] == 0 { &mut self.torque_off } else { &mut self.torque_on } += 1;
            if self.stuck && id == 1 {
                return;
            }
        }
        let table = &mut self.tables[usize::from(id) - 1];
        table[addr..][..data.len()].copy_from_slice(data);
        if addr == usize::from(xl330::GOAL_POSITION) {
            table[usize::from(xl330::PRESENT_POSITION)..][..4].copy_from_slice(data);
        }
    }
}

struct Line<'a>(&'a RefCell<Servos>);

impl HalfDuplexSerial for Line<'_> {
    type Error = ();

    fn write_all(&mut self, bytes: &[u8]) -> Result<(), ()> {
        let mut servos = self.0.borrow_mut();
        let mut copy = [0; packet::MAX_PACKET];
        let copy = &mut copy[..bytes.len()];
        copy.copy_from_slice(bytes);
        let request = packet::decode(copy).unwrap();
        let (id, p) = (request.id, request.params);
        let word = |at: usize| usize::from(u16::from_le_bytes([p[at], p[at + 1]]));
        servos.instructions[usize::from(request.instruction)] += 1;
        let (queued, told_off) = (servos.len, servos.torque_off);
        // The body's IMU board shares the bus, so a write names one servo, and a Sync Read all it means.
        let imu = request.instruction == 0x02 && id == imu_to_dxl::ID;
        let known = |id: &u8| (1..=SERVOS as u8).contains(id);
        let named = if request.instruction == 0x82 { id == packet::BROADCAST && p.len() > 4 && p[4..].iter().all(known) } else { imu || known(&id) };
        assert!(named, "{:#x} to {id}: {p:?}", request.instruction);
        match request.instruction {
            0x01 => {
                let table = servos.tables[usize::from(id) - 1];
                servos.answer(id, [&table[..2], &table[6..7]]);
            }
            0x02 if imu => {
                assert_eq!((word(0), word(2)), (124, 20));
                let seq = servos.imu_stuck.unwrap_or((servos.now_us * 120 / 1_000_000) as u16);
                let sample = servos.imu;
                servos.imu_reads += 1;
                servos.answer(id, [&sample, &seq.to_le_bytes()]);
            }
            0x02 => {
                let table = servos.tables[usize::from(id) - 1];
                servos.answer(id, [&table[word(0)..][..word(2)], &[]]);
            }
            0x03 => {
                servos.store(id, word(0), &p[2..]);
                servos.answer(id, [&[], &[]]);
            }
            0x82 => {
                for &id in &p[4..] {
                    let table = servos.tables[usize::from(id) - 1];
                    servos.answer(id, [&table[word(0)..][..word(2)], &[]]);
                }
            }
            other => panic!("instruction {other:#x}"),
        }
        servos.now_us += 10 * (bytes.len() + servos.len - queued) as u64;
        if servos.torque_off > told_off {
            servos.off_us = servos.now_us;
        }
        Ok(())
    }

    fn read_byte_timeout(&mut self, _: u32) -> Result<Option<u8>, ()> {
        let mut servos = self.0.borrow_mut();
        let byte = servos.reply[..servos.len].get(servos.read).copied();
        servos.read += usize::from(byte.is_some());
        Ok(byte)
    }

    fn flush_rx(&mut self) -> Result<(), ()> {
        let mut servos = self.0.borrow_mut();
        (servos.len, servos.read) = (0, 0);
        Ok(())
    }
}

fn place(servo: Servo) -> ServoConfig {
    ServoConfig {
        id: servo as u8 + 1, reversed: servo == Servo::RightKnee, drive_mode_reversed: false, homing_offset: 0, zero_steps: xl330::CENTRE,
        min_rad: if servo == Servo::Beak { 0.0 } else { -1.5 }, max_rad: 1.5, max_rad_s: 8.0,
    }
}

// ---- The board ----

/// 1 g along z, and no turning.
const LEVEL: [u8; 18] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x20];
const IDENTITY: Quaternion = Quaternion { w: 1.0, x: 0.0, y: 0.0, z: 0.0 };

enum Imu {
    Absent,
    /// Stands upright whenever it is asked.
    Upright,
    OnServoBus(DxlBodyImu),
}
impl BodyImu for Imu {
    fn poll<S: HalfDuplexSerial>(&mut self, servo_bus: Option<BusReader<S>>, now_us: u64) -> Option<ImuSample> {
        match self {
            Self::Absent => None,
            Self::Upright => Some(ImuSample { rotation: IDENTITY, gyro_rad_s: [0.0; 3], feels_g: 1.0, at_us: now_us }),
            Self::OnServoBus(imu) => BodyImu::poll(imu, servo_bus, now_us),
        }
    }
}

#[derive(Debug)]
struct Board<'a>(&'a Cell<Senses>);
impl MotionBoard for Board<'_> {
    fn sense(&mut self, _: u64) -> Senses {
        self.0.get()
    }
}

// ---- The cable ----

/// Frames in place, as many as the gadget's queue holds.
struct Frames {
    frames: [([u8; 2048], usize); 8],
    first: usize,
    count: usize,
}

impl Frames {
    fn new() -> Self {
        Self { frames: [([0; 2048], 0); 8], first: 0, count: 0 }
    }
    fn push(&mut self, frame: &[u8]) -> bool {
        if self.count == self.frames.len() {
            return false;
        }
        let (place, len) = &mut self.frames[(self.first + self.count) % 8];
        place[..frame.len()].copy_from_slice(frame);
        (*len, self.count) = (frame.len(), self.count + 1);
        true
    }
    fn pop(&mut self) -> Option<&[u8]> {
        self.count = self.count.checked_sub(1)?;
        let (frame, len) = &self.frames[self.first];
        self.first = (self.first + 1) % 8;
        Some(&frame[..*len])
    }
}

struct Cable {
    up: bool,
    to_duck: Frames,
    to_host: Frames,
    typed: Vec<u8>,
    printed: Vec<u8>,
}

impl EthernetPort for Cable {
    fn link_up(&self) -> bool {
        self.up
    }
    fn send_frame(&mut self, frame: &[u8]) -> bool {
        self.up && self.to_host.push(frame)
    }
    fn receive_frame(&mut self, take: impl FnOnce(&[u8])) -> bool {
        self.to_duck.pop().map(take).is_some()
    }
}

impl ConsolePort for Cable {
    fn read(&mut self, out: &mut [u8]) -> usize {
        let len = out.len().min(self.typed.len());
        out[..len].copy_from_slice(&self.typed[..len]);
        self.typed.drain(..len);
        len
    }
    /// A slow reader.
    fn write(&mut self, bytes: &[u8]) -> usize {
        let len = bytes.len().min(100);
        self.printed.extend_from_slice(&bytes[..len]);
        len
    }
}

const DUCK: Endpoint = Endpoint::new([2, 0, 0, 0, 0, 2], [192, 0, 2, 2], 7788);
const HOST: Endpoint = Endpoint::new([2, 0, 0, 0, 0, 1], [192, 0, 2, 1], 50_000);
const OTHER: Endpoint = Endpoint::new([2, 0, 0, 0, 0, 3], [192, 0, 2, 3], 50_000);

fn udp(from: &Endpoint, payload: &[u8]) -> ([u8; net::ETH_MAX_FRAME], usize) {
    let mut frame = [0; net::ETH_MAX_FRAME];
    let len = build_udp(&mut frame, from, &DUCK, 1, payload).unwrap();
    (frame, len)
}

/// A camera whose pixels count up.
struct Pattern {
    size: [u16; 2],
    held: bool,
}
impl CameraStream for Pattern {
    fn is_there(&self) -> bool {
        true
    }
    fn hold(&mut self) -> Option<[u16; 2]> {
        self.held = true;
        Some(self.size)
    }
    fn read(&mut self, at: usize, out: &mut [u8]) {
        assert!(self.held);
        out.iter_mut().enumerate().for_each(|(i, byte)| *byte = (at + i) as u8);
    }
    fn release(&mut self) {
        self.held = false;
    }
}

/// An encoder whose pictures wait in a queue, and whose bytes count up from the picture's time.
#[derive(Default)]
struct Film {
    frames: std::collections::VecDeque<H264Meta>,
    held: bool,
    keys_asked: usize,
}
impl H264Stream for Film {
    fn is_there(&self) -> bool {
        true
    }
    fn hold(&mut self) -> Option<H264Meta> {
        assert!(!self.held);
        self.held = !self.frames.is_empty();
        self.frames.front().copied()
    }
    fn read(&self, offset: usize, out: &mut [u8]) {
        assert!(self.held);
        let first = self.frames[0].pts_ms as usize;
        out.iter_mut().enumerate().for_each(|(i, byte)| *byte = (first + offset + i) as u8);
    }
    fn release(&mut self) {
        assert!(std::mem::take(&mut self.held));
        self.frames.pop_front();
    }
    fn request_keyframe(&mut self) {
        self.keys_asked += 1;
    }
}

// ---- The bench ----

struct Bench<'a> {
    motion: MotionCore<'a, Line<'a>, Imu, Board<'a>>,
    io: IoCore<'a>,
    servos: &'a RefCell<Servos>,
    senses: &'a Cell<Senses>,
    link: UdpLink,
    cable: Cable,
    now_us: u64,
    pace_us: u64,
    /// The host sends an empty datagram before each step, once it drives.
    alive: bool,
    state: Option<RobotState>,
    refused: u32,
    eyes: Option<Eyes<'a>>,
}

struct Parts {
    servos: RefCell<Servos>,
    senses: Cell<Senses>,
    bridge: Bridge,
    policy: Vec<u8>,
}

impl Parts {
    fn new() -> Self {
        Self { servos: RefCell::new(Servos::new()), senses: Cell::default(), bridge: Bridge::new(), policy: policy(61, 14) }
    }

    fn bench(&mut self, config: Config, imu: bool) -> Bench<'_> {
        self.bench_with(config, if imu { Imu::Upright } else { Imu::Absent })
    }

    fn bench_with(&mut self, config: Config, imu: Imu) -> Bench<'_> {
        let (io, mut end) = self.bridge.split();
        let eyes = end.take_eyes();
        let map = ServoMap::new(Servo::ALL.map(place)).unwrap();
        // The runtime must not let it.
        let bus = BusConfig { policy: BusPolicy::VerifiedSyncWriteSafe(SyncWriteAllowed::after_bench_check()), ..BusConfig::default() };
        let mut motion = MotionCore::new(DxlBus::new(Line(&self.servos), bus), map, config, imu, Board(&self.senses), end).unwrap();
        let store = Box::leak(Box::new(PolicyStore::new(&mut [])));
        store.add(PolicySlot::Walk, "velstand.onnx", &self.policy).unwrap();
        store.add(PolicySlot::SitToggle, "sitstand.onnx", &self.policy).unwrap();
        store.add(PolicySlot::StandUp, "standup.onnx", &self.policy).unwrap();
        store.install(motion.duck()).unwrap();
        let link = UdpLink::new(NetConfig::from_args(DUCK.mac, "").unwrap());
        let cable = Cable { up: true, to_duck: Frames::new(), to_host: Frames::new(), typed: Vec::new(), printed: Vec::new() };
        Bench {
            motion, io: IoCore::new(io), servos: &self.servos, senses: &self.senses, link, cable, now_us: 1_000_000, pace_us: TICK_US, alive: true, state: None,
            refused: 0, eyes,
        }
    }
}

impl Bench<'_> {
    fn poll(&mut self) {
        self.poll_with(&mut NoAudio, &mut NoCamera);
    }

    fn poll_with(&mut self, audio: &mut impl AudioStream, camera: &mut impl CameraStream) {
        self.io.poll(self.now_us, &mut [&mut self.link.on(&mut self.cable)], audio, camera);
    }

    fn film(&mut self, camera: &mut impl CameraStream, film: &mut Film) {
        self.io.poll_with_h264(self.now_us, &mut [&mut self.link.on(&mut self.cable)], &mut NoAudio, camera, film);
    }

    /// Puts it on the cable, for the next poll.
    fn hand_over(&mut self, message: Message) {
        let mut datagram = [0; DATAGRAM];
        let len = message.encode_into(&mut datagram).unwrap();
        let (frame, len) = udp(&HOST, &datagram[..len]);
        assert!(self.cable.to_duck.push(&frame[..len]));
    }

    fn from(&mut self, host: &Endpoint, message: &Message) {
        let mut datagram = [0; DATAGRAM];
        let len = message.encode_into(&mut datagram).unwrap();
        let (frame, len) = udp(host, &datagram[..len]);
        assert!(self.cable.to_duck.push(&frame[..len]));
        self.poll();
    }

    fn say(&mut self, message: Message) {
        self.from(&HOST, &message);
    }

    /// One step of core 1, then what core 0 makes of it and the host reads.
    fn step(&mut self) {
        self.now_us += self.pace_us;
        if self.alive && self.io.is_driven() {
            let (frame, len) = udp(&HOST, &[]);
            assert!(self.cable.to_duck.push(&frame[..len]));
            self.poll();
        }
        self.servos.borrow_mut().now_us = self.now_us;
        self.motion.tick(|| self.servos.borrow().now_us);
        self.poll();
        self.listen();
    }

    fn listen(&mut self) {
        while let Some(frame) = self.cable.to_host.pop() {
            let Ok(Packet::Udp { src, dst, payload }) = parse_frame(frame) else { continue };
            assert_eq!((src, dst), (DUCK, HOST));
            if Reassembler::is_part(payload) {
                continue;
            }
            match Message::decode(payload).unwrap().unwrap().0 {
                Message::State(state) => self.state = Some(state),
                Message::Refused(kind) => self.refused |= 1 << (kind - kind::INIT),
                Message::FaceReflex(_) => {}
                other => panic!("{other:?}"),
            }
        }
    }

    fn pushing(&self) -> usize {
        self.servos.borrow().pushing()
    }

    fn state(&self) -> &RobotState {
        self.state.as_ref().expect("a state")
    }

    fn limited_by(&self) -> &str {
        self.state().telemetry.limited_by.as_str()
    }

    fn steps(&mut self, count: usize, say: Option<Message>) {
        for _ in 0..count {
            if let Some(message) = say {
                self.say(message);
            }
            self.step();
        }
    }

    fn walk(&mut self) {
        self.steps(2, None);
        self.say(Message::Enable);
        self.steps(60, None);
        assert_eq!(self.state().mode, WireMode::Stand, "{}", self.limited_by());
        self.steps(20, Some(Message::Drive([0.3, 0.0, 0.0])));
        assert_eq!(self.state().mode, WireMode::Walk);
    }
}

/// An ONNX file of one layer whose weights are all zero: it keeps the standing pose.
fn policy(inputs: usize, outputs: usize) -> Vec<u8> {
    fn varint(mut value: usize, out: &mut Vec<u8>) {
        while value >= 0x80 {
            out.push(value as u8 | 0x80);
            value >>= 7;
        }
        out.push(value as u8);
    }
    fn field(number: usize, content: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        varint(number << 3 | 2, &mut out);
        varint(content.len(), &mut out);
        [&out, content].concat()
    }
    fn int(number: usize, value: usize) -> Vec<u8> {
        let mut out = Vec::new();
        varint(number << 3, &mut out);
        varint(value, &mut out);
        out
    }
    let tensor = |name: &str, dims: &[usize]| {
        let shape: Vec<u8> = dims.iter().flat_map(|&d| int(1, d)).collect();
        [shape, int(2, 1), field(9, &vec![0; 4 * dims.iter().product::<usize>()]), field(8, name.as_bytes())].concat()
    };
    let gemm = [
        field(1, b"obs"), field(1, b"w"), field(1, b"b"), field(2, b"act"), field(4, b"Gemm"), field(5, &[field(1, b"transB"), int(3, 1)].concat()),
    ];
    let graph = [
        field(1, &gemm.concat()), field(5, &tensor("w", &[outputs, inputs])), field(5, &tensor("b", &[outputs])), field(11, &field(1, b"obs")),
        field(12, &field(1, b"act")),
    ];
    [int(1, 8), field(7, &graph.concat())].concat()
}

// ---- Tests ----

#[test]
fn a_host_finds_the_duck_drives_it_and_reads_it_back() {
    let mut parts = Parts::new();
    let mut bench = parts.bench(Config::default(), true);
    let mut frame = [0; net::ETH_MAX_FRAME];
    let len = build_arp(&mut frame, net::ARP_OP_REQUEST, &HOST, &Endpoint::new([0; 6], DUCK.ip, 0)).unwrap();
    bench.cable.to_duck.push(&frame[..len]);
    let len = build_icmp(&mut frame, net::ICMP_ECHO_REQUEST, &HOST, &DUCK, 7, b"\0\x01\0\x02abc").unwrap();
    bench.cable.to_duck.push(&frame[..len]);
    bench.poll();
    let arp = Packet::Arp { op: net::ARP_OP_REPLY, sender_mac: DUCK.mac, sender_ip: DUCK.ip, target_ip: HOST.ip };
    assert_eq!(parse_frame(bench.cable.to_host.pop().unwrap()), Ok(arp));
    let Ok(Packet::Icmp { kind: net::ICMP_ECHO_REPLY, body, .. }) = parse_frame(bench.cable.to_host.pop().unwrap()) else { panic!("no echo") };
    assert_eq!(body, b"\0\x01\0\x02abc");
    // Nobody is told anything before somebody speaks, and an empty datagram is enough.
    bench.step();
    assert_eq!((bench.state, bench.io.is_driven()), (None, false));
    let (frame, len) = udp(&HOST, &[]);
    bench.cable.to_duck.push(&frame[..len]);
    bench.poll();
    bench.step();
    assert_eq!(bench.state().mode, WireMode::Limp);

    let before = COUNT.get();
    bench.walk();
    assert_eq!(COUNT.get() - before, 0, "neither core allocates");
    let state = *bench.state();
    let servos = parts.servos.borrow();
    for servo in Servo::ALL {
        let table = &servos.tables[servo as usize];
        let steps = i32::from_le_bytes(*table[usize::from(xl330::PRESENT_POSITION)..].first_chunk().unwrap());
        // The state was made before the step's goals went out, and the pose no longer changes.
        assert_eq!(state.joints_rad[servo as usize], place(servo).to_radians(steps), "{servo:?}");
        assert_eq!(state.temps_c[servo as usize], 30.0 + servo as usize as f32);
    }
    assert!((state.joints_rad[Servo::LeftHipPitch as usize] + 0.458).abs() < 0.002);
    assert_eq!((state.battery_v, servos.pushing()), (5.0, SERVOS));
    let slot = state.telemetry.policy_slots[0];
    assert_eq!((slot.model.as_str(), slot.active, state.telemetry.policy_model.as_str()), ("velstand.onnx", true, "velstand.onnx"));
}

#[test]
fn a_supply_outside_the_limits_gets_no_torque() {
    for (tenths, fault) in [(72, "too_high_voltage: left_hip_yaw"), (40, "too_low_voltage")] {
        let mut parts = Parts::new();
        parts.servos.borrow_mut().volts(tenths);
        let mut bench = parts.bench(Config::default(), true);
        bench.say(Message::Init);
        bench.steps(10, None);
        bench.say(Message::Init);
        bench.steps(10, None);
        assert_eq!(bench.limited_by(), fault);
        assert!((bench.state().battery_v - f32::from(tenths) / 10.0).abs() < 1e-3);
        assert_eq!(parts.servos.borrow().torque_on, 0);
    }
    // A pack, once somebody has measured it and says so.
    let pack = Config { supply: Supply::Pack2S(AboveRating::accepted_by_operator()), servo_low_v: 6.8, servo_too_low_v: 6.4, servo_too_high_v: 7.6, ..Config::default() };
    let mut parts = Parts::new();
    parts.servos.borrow_mut().volts(72);
    let mut bench = parts.bench(pack, true);
    bench.walk();
    let servos = parts.servos.borrow();
    assert_eq!(servos.pushing(), SERVOS);
    assert!(servos.tables.iter().all(|t| t[usize::from(xl330::GOAL_PWM)..][..2] == 885u16.to_le_bytes()));
}

/// The robot as it is: its pack, servos that all report their supply, and the IMU on their bus.
#[test]
fn on_the_robots_pack_and_imu_it_walks_within_its_time() {
    let config = Config { supply: Supply::Pack2S(AboveRating::accepted_by_operator()), servo_low_v: 6.8, servo_too_low_v: 6.4, servo_too_high_v: 8.4, ..Config::default() };
    let breaks: [(fn(&mut Servos), &str, usize); 6] = [
        (|s| s.tables[3][usize::from(xl330::HARDWARE_ERROR)] = 0x05, "servo_alert: left_knee", 1),
        (|s| s.tables[3][usize::from(xl330::HARDWARE_ERROR)] = 0x20, "servo_alert: left_knee", 1),
        // The board answers, but measures nothing new.
        (|s| s.imu_stuck = Some((s.now_us * 120 / 1_000_000) as u16), "imu_lost", 3),
        (|s| s.imu = [0; 18], "imu_lost", 3),
        // On its back, turned about x.
        (|s| (s.imu[7], s.imu[17]) = (0x3c, 0xe0), "fell", 10),
        (|_| {}, "none", 20),
    ];
    for (harm, name, most) in breaks {
        let mut parts = Parts::new();
        parts.servos.borrow_mut().on_a_pack();
        let mut bench = parts.bench_with(config, Imu::OnServoBus(DxlBodyImu::new(BodyMount::after_tilt_check(IDENTITY))));
        let before = COUNT.get();
        bench.walk();
        let mut longest_us = 0;
        for _ in 0..30 {
            let reads = bench.servos.borrow().imu_reads;
            bench.say(Message::Drive([0.3, 0.0, 0.0]));
            bench.step();
            assert_eq!(bench.servos.borrow().imu_reads, reads + 1, "one read a step");
            longest_us = longest_us.max(bench.servos.borrow().now_us - bench.now_us);
        }
        assert_eq!(COUNT.get() - before, 0, "neither core allocates");
        // Every byte of a step at 1 Mbaud, in and out. The rest of the 20 ms is for the gaps and the policy.
        assert!((10_000..14_000).contains(&longest_us), "{longest_us} us");
        assert_eq!((bench.state().mode, bench.pushing(), bench.state().battery_v), (WireMode::Walk, SERVOS, 7.5));
        harm(&mut bench.servos.borrow_mut());
        let steps = (1..=most).find(|_| {
            bench.steps(1, Some(Message::Drive([0.3, 0.0, 0.0])));
            bench.pushing() == 0
        });
        assert_eq!((bench.limited_by(), steps.is_some()), (name, name != "none"));
    }
}

#[test]
fn every_stop_takes_the_torque_in_one_step_and_holds() {
    let stops: [(fn(&mut Bench, &Cell<Senses>), &str); 5] = [
        (|b, _| b.say(Message::EStop), "emergency_stop"),
        // Not the driver.
        (|b, _| b.from(&OTHER, &Message::EStop), "emergency_stop"),
        (|b, _| {
            b.cable.typed.extend(b"estop\r");
            b.io.poll_console(b.now_us, &mut b.cable, "");
        }, "emergency_stop"),
        (|_, s| s.set(Senses { button_down: true, soc_temp_mc: None }), "face_button"),
        (|_, s| s.set(Senses { button_down: false, soc_temp_mc: Some(115_000) }), "soc_too_hot"),
    ];
    for (stop, name) in stops {
        let mut parts = Parts::new();
        let mut bench = parts.bench(Config::default(), true);
        let (servos, senses) = (bench.servos, bench.senses);
        bench.walk();
        // It waits when the stop comes, and must not undo it.
        bench.say(Message::Init);
        stop(&mut bench, senses);
        bench.step();
        assert_eq!((servos.borrow().pushing(), bench.state().mode, bench.limited_by()), (0, WireMode::EmergencyStop, name));
        assert_ne!(bench.refused & 1, 0, "Init is refused");
        bench.say(Message::Enable);
        bench.steps(5, None);
        assert_eq!((servos.borrow().pushing(), bench.refused & 2), (0, 2), "{name}");
        // The button and the heat keep it off for as long as they last.
        let lasting = senses.get() != Senses::default();
        bench.say(Message::Init);
        bench.steps(10, None);
        assert_eq!(servos.borrow().pushing(), if lasting { 0 } else { SERVOS }, "{name}");
        // Cooler, but not cool.
        senses.set(Senses { button_down: false, soc_temp_mc: Some(if name == "soc_too_hot" { 105_000 } else { 60_000 }) });
        bench.say(Message::Init);
        bench.steps(10, None);
        assert_eq!(servos.borrow().pushing(), if name == "soc_too_hot" { 0 } else { SERVOS }, "{name}");
        senses.set(Senses { button_down: false, soc_temp_mc: Some(104_999) });
        bench.say(Message::Init);
        bench.steps(10, None);
        assert_eq!(servos.borrow().pushing(), SERVOS, "{name}");
    }
}

#[test]
fn a_driver_that_only_listens_ends_the_walk_and_not_the_stance() {
    let mut parts = Parts::new();
    // A longer deadman is not to be had.
    let mut bench = parts.bench(Config { deadman_us: 2_000_000, ..Config::default() }, true);
    // The last command is 20 ms old then.
    bench.walk();
    bench.steps(11, None);
    assert_eq!((bench.limited_by(), bench.state().telemetry.move_requested[0]), ("none", 0.3));
    bench.steps(1, None);
    assert_eq!((bench.limited_by(), bench.state().telemetry.move_requested), ("deadman", [0.0; 3]));
    bench.steps(100, None);
    assert_eq!((bench.state().mode, bench.state().telemetry.move_applied, bench.pushing()), (WireMode::Stand, [0.0; 3], SERVOS));
}

/// The application closes, or the Wi-Fi drops out, for longer than a session lasts.
#[test]
fn a_silent_link_leaves_the_duck_as_it_was() {
    let states: [(&str, fn(&mut Bench), WireMode, &str); 7] = [
        ("limp", |_| {}, WireMode::Limp, "limp"),
        // Slow steps, so that the start is still under way.
        ("arming", |b| {
            b.say(Message::Init);
            b.pace_us = 60_000;
            b.steps(1, None);
            assert!(b.pushing() < SERVOS);
        }, WireMode::Idle, "held"),
        ("homing", |b| {
            b.say(Message::Init);
            b.steps(5, None);
        }, WireMode::Idle, "held"),
        ("holding", |b| {
            b.say(Message::Init);
            b.steps(60, None);
            assert_eq!(b.state().telemetry.policy_mode.as_str(), "held");
        }, WireMode::Idle, "held"),
        ("standing", |b| {
            b.say(Message::Enable);
            b.steps(60, None);
            assert_eq!(b.state().mode, WireMode::Stand);
        }, WireMode::Stand, "walk"),
        ("walking", |b| b.walk(), WireMode::Stand, "walk"),
        ("a skill", |b| {
            b.walk();
            b.steps(40, None);
            b.say(Message::Skill(SkillRequest::SitToggle));
            b.steps(1, None);
            assert_eq!(b.state().telemetry.policy_mode.as_str(), "sitstand");
        }, WireMode::Stand, "sitstand"),
    ];
    for (what, bring, mode, policy_mode) in states {
        let mut parts = Parts::new();
        let mut bench = parts.bench(Config::default(), true);
        bench.steps(2, Some(Message::Relax));
        bring(&mut bench);
        (bench.alive, bench.refused) = (false, 0);
        let (heard_us, mut pushing, told_off) = (bench.now_us, bench.pushing(), bench.servos.borrow().torque_off);
        while bench.now_us - heard_us < 3 * io::SESSION_US {
            bench.step();
            assert!(bench.pushing() >= pushing, "{what}");
            pushing = bench.pushing();
        }
        assert!(!bench.io.is_driven(), "{what}");
        assert_eq!(pushing, if what == "limp" { 0 } else { SERVOS }, "{what}");
        // The driver is back, and finds the duck as it was, but for the walk, which has ended.
        (bench.alive, bench.pace_us) = (true, TICK_US);
        let (frame, len) = udp(&HOST, &[]);
        assert!(bench.cable.to_duck.push(&frame[..len]));
        bench.poll();
        bench.steps(1, None);
        let telemetry = bench.state().telemetry;
        assert_eq!((bench.state().mode, telemetry.policy_mode.as_str(), telemetry.move_requested, telemetry.move_applied), (mode, policy_mode, [0.0; 3], [0.0; 3]), "{what}");
        assert_eq!(bench.limited_by(), if matches!(what, "walking" | "a skill") { "deadman" } else { "none" }, "{what}");
        if policy_mode == "walk" {
            bench.steps(20, Some(Message::Drive([0.3, 0.0, 0.0])));
            assert_eq!((bench.state().mode, bench.limited_by()), (WireMode::Walk, "none"), "{what}");
        }
        assert_eq!((bench.refused, bench.servos.borrow().torque_off), (0, told_off), "{what}");
    }
}

#[test]
fn a_silent_link_ends_the_walk_in_time() {
    let mut parts = Parts::new();
    let mut bench = parts.bench(Config::default(), true);
    // The last command is 20 ms old then.
    bench.walk();
    bench.alive = false;
    bench.steps(11, None);
    assert_eq!((bench.limited_by(), bench.state().telemetry.move_requested[0]), ("none", 0.3));
    bench.steps(1, None);
    assert_eq!((bench.limited_by(), bench.state().telemetry.move_requested, bench.pushing()), ("deadman", [0.0; 3], SERVOS));
}

#[test]
fn every_stop_still_works_once_the_driver_is_gone() {
    let stops: [(fn(&mut Bench), WireMode, &str); 5] = [
        (|b| b.say(Message::EStop), WireMode::EmergencyStop, "emergency_stop"),
        (|b| {
            b.cable.typed.extend(b"estop\r");
            b.io.poll_console(b.now_us, &mut b.cable, "");
        }, WireMode::EmergencyStop, "emergency_stop"),
        (|b| b.senses.set(Senses { button_down: true, soc_temp_mc: None }), WireMode::EmergencyStop, "face_button"),
        (|b| b.senses.set(Senses { button_down: false, soc_temp_mc: Some(runtime::CRITICAL_MC) }), WireMode::EmergencyStop, "soc_too_hot"),
        (|b| b.say(Message::Relax), WireMode::Limp, "deadman"),
    ];
    for (stop, mode, name) in stops {
        let mut parts = Parts::new();
        let mut bench = parts.bench(Config::default(), true);
        bench.walk();
        bench.alive = false;
        bench.steps(100, None);
        assert_eq!((bench.io.is_driven(), bench.pushing()), (false, SERVOS), "{name}");
        stop(&mut bench);
        bench.step();
        let off_us = bench.servos.borrow().off_us;
        assert_eq!(bench.pushing(), 0, "{name}");
        assert!((bench.now_us..bench.now_us + 10_000).contains(&off_us), "{name}: in the same step");
        // Whoever comes back is told.
        let (frame, len) = udp(&HOST, &[]);
        assert!(bench.cable.to_duck.push(&frame[..len]));
        bench.poll();
        bench.step();
        assert_eq!((bench.pushing(), bench.state().mode, bench.limited_by()), (0, mode, name));
    }
}

/// However long nobody spoke before it.
#[test]
fn a_first_word_in_the_middle_of_a_step_starts_the_duck() {
    let mut parts = Parts::new();
    let (mut io, end) = parts.bridge.split();
    let map = ServoMap::new(Servo::ALL.map(place)).unwrap();
    let mut motion = MotionCore::new(DxlBus::new(Line(&parts.servos), BusConfig::default()), map, Config::default(), Imu::Upright, Board(&parts.senses), end).unwrap();
    assert!(io.send(1_000_000, &Message::Relax));
    // The step has looked for a word already when it asks for the time of the release. Now `Init` comes.
    let (io, looks) = (RefCell::new(io), Cell::new(0));
    motion.tick(|| {
        if looks.replace(looks.get() + 1) == 1 {
            assert!(io.borrow_mut().send(1_300_000, &Message::Init));
        }
        1_300_000
    });
    for step in 1..10 {
        let now_us = 1_300_000 + step * TICK_US;
        motion.tick(|| now_us);
    }
    assert_eq!(parts.servos.borrow().pushing(), SERVOS);
}

#[test]
fn a_word_that_comes_too_late_changes_nothing() {
    // Core 1 stood still, and finds an old command. It refuses that, ends the walk and stands.
    let mut parts = Parts::new();
    let mut bench = parts.bench(Config::default(), true);
    bench.walk();
    bench.say(Message::Head([0.2; 4]));
    bench.now_us += 300_000;
    bench.step();
    assert_eq!((bench.pushing(), bench.limited_by()), (SERVOS, "deadman"));
    assert_ne!(bench.refused & 1 << (kind::HEAD - kind::INIT), 0);
    // The time passes while the step takes the commands.
    let mut parts = Parts::new();
    let mut bench = parts.bench(Config::default(), true);
    bench.walk();
    bench.say(Message::Head([0.2; 4]));
    let (now_us, looks) = (bench.now_us, Cell::new(0));
    bench.motion.tick(|| now_us + if looks.replace(looks.get() + 1) == 0 { 0 } else { 300_000 });
    bench.poll();
    bench.listen();
    assert_eq!((bench.pushing(), bench.limited_by()), (SERVOS, "deadman"));
    assert_ne!(bench.refused & 1 << (kind::HEAD - kind::INIT), 0);
}

#[test]
fn a_stop_is_not_cleared_before_it_was_seen_to_work() {
    let mut parts = Parts::new();
    let mut bench = parts.bench(Config::default(), true);
    bench.walk();
    // First while it walks, then with that stop still latched.
    for _ in 0..2 {
        bench.refused = 0;
        bench.say(Message::EStop);
        bench.say(Message::Init);
        for _ in 0..20 {
            bench.step();
            assert_eq!((bench.pushing(), bench.state().mode, bench.limited_by()), (0, WireMode::EmergencyStop, "emergency_stop"));
        }
        assert_eq!(bench.refused, 1, "Init");
    }
    bench.say(Message::Init);
    bench.steps(10, None);
    assert_eq!(bench.pushing(), SERVOS);
    // Seen, but one servo keeps its torque: there is nothing to start from yet.
    bench.servos.borrow_mut().stuck = true;
    bench.say(Message::EStop);
    for _ in 0..20 {
        bench.refused = 0;
        bench.step();
        bench.say(Message::Init);
        bench.poll();
        assert_eq!(bench.pushing(), 1);
    }
    assert_eq!((bench.refused, bench.limited_by()), (1, "not_off: left_hip_yaw"));
    bench.servos.borrow_mut().stuck = false;
    bench.steps(10, None);
    assert_eq!((bench.pushing(), bench.state().mode), (0, WireMode::EmergencyStop), "none of them waited");
    bench.say(Message::Init);
    bench.steps(10, None);
    assert_eq!(bench.pushing(), SERVOS);
    // A step's own try confirmed the stop. The next stop has to ask every servo by itself.
    bench.servos.borrow_mut().stuck = true;
    bench.say(Message::EStop);
    // Its first try is before the step, which makes the second.
    bench.step();
    assert_eq!(bench.pushing(), 1);
    bench.servos.borrow_mut().stuck = false;
    bench.step();
    assert_eq!(bench.pushing(), 0);
    let before = bench.servos.borrow().torque_off;
    bench.say(Message::EStop);
    bench.step();
    assert_eq!(bench.servos.borrow().torque_off - before, SERVOS);
}

/// Whoever resets the board stops the duck first, and waits for the servos' word.
#[test]
fn a_stop_from_outside_is_over_only_once_every_servo_confirmed_it() {
    let mut parts = Parts::new();
    let (mut io, end) = parts.bridge.split();
    let stopper = end.stopper();
    let map = ServoMap::new(Servo::ALL.map(place)).unwrap();
    let mut motion = MotionCore::new(DxlBus::new(Line(&parts.servos), BusConfig::default()), map, Config::default(), Imu::Upright, Board(&parts.senses), end).unwrap();
    let mut now_us = 1_000_000;
    let mut step = || {
        now_us += TICK_US;
        motion.tick(|| now_us);
        (now_us, parts.servos.borrow().pushing())
    };
    assert!(!stopper.is_off(), "nobody has looked yet");
    let (at_us, _) = step();
    assert!(stopper.is_off());
    assert!(io.send(at_us, &Message::Init));
    for _ in 0..10 {
        step();
        assert!(!stopper.is_off(), "from the step on that takes the command");
    }
    // A command that waits behind the stop does not outlive it, and one servo keeps its torque at first.
    let at_us = step().0;
    parts.servos.borrow_mut().stuck = true;
    assert!(io.send(at_us, &Message::Init));
    stopper.stop();
    assert!(!stopper.is_off());
    assert_eq!((step().1, stopper.is_off()), (1, false));
    parts.servos.borrow_mut().stuck = false;
    for _ in 0..10 {
        assert_eq!((step().1, stopper.is_off()), (0, true));
    }
    // It was off already, and still the next stop has to be carried out first.
    stopper.stop();
    assert!(!stopper.is_off());
    assert_eq!((step().1, stopper.is_off()), (0, true));
}

/// The button is a stop too, and core 0 learns of it only with the next state.
#[test]
fn an_init_from_before_the_button_was_known_is_too_old() {
    let mut parts = Parts::new();
    let (mut io, end) = parts.bridge.split();
    let map = ServoMap::new(Servo::ALL.map(place)).unwrap();
    let mut motion = MotionCore::new(DxlBus::new(Line(&parts.servos), BusConfig::default()), map, Config::default(), Imu::Upright, Board(&parts.senses), end).unwrap();
    let mut now_us = 1_000_000;
    let mut steps = |count: usize| {
        for _ in 0..count {
            now_us += TICK_US;
            motion.tick(|| now_us);
        }
        (now_us, parts.servos.borrow().pushing())
    };
    let (at_us, _) = steps(1);
    assert!(io.send(at_us, &Message::Init));
    assert_eq!(steps(10).1, SERVOS);
    parts.senses.set(Senses { button_down: true, soc_temp_mc: None });
    assert_eq!(steps(1).1, 0);
    parts.senses.set(Senses::default());
    let (at_us, _) = steps(1);
    assert!(io.send(at_us, &Message::Init));
    let (at_us, pushing) = steps(10);
    assert_eq!(pushing, 0);
    assert_eq!(io.take().map(|snapshot| snapshot.stop_seen), Some(1));
    assert!(io.send(at_us, &Message::Init));
    assert_eq!(steps(10).1, SERVOS);
}

#[test]
fn many_releases_cost_the_bus_one() {
    let mut parts = Parts::new();
    let mut bench = parts.bench(Config::default(), true);
    bench.walk();
    let flood = |bench: &mut Bench, last: Message| {
        let before = bench.servos.borrow().torque_off;
        (0..bridge::COMMANDS - 1).for_each(|_| bench.say(Message::Relax));
        bench.say(last);
        bench.step();
        assert_eq!(bench.pushing(), 0);
        bench.servos.borrow().torque_off - before
    };
    assert_eq!(flood(&mut bench, Message::Relax), SERVOS);
    assert_eq!((bench.state().mode, flood(&mut bench, Message::Relax)), (WireMode::Limp, 0));
    // A stop goes first, and is one release with all of them.
    bench.walk();
    assert_eq!(flood(&mut bench, Message::EStop), SERVOS);
    assert_eq!((bench.state().mode, bench.limited_by()), (WireMode::EmergencyStop, "emergency_stop"));
}

/// Every bench asks for Sync Write, and [`Line`] looks at every packet: here all that write are seen.
#[test]
fn no_write_is_ever_a_broadcast() {
    let mut parts = Parts::new();
    let mut bench = parts.bench(Config::default(), true);
    bench.walk();
    bench.say(Message::Skill(SkillRequest::SitToggle));
    bench.steps(5, None);
    bench.say(Message::EStop);
    bench.steps(2, None);
    bench.say(Message::Init);
    bench.steps(30, None);
    bench.say(Message::Relax);
    bench.steps(2, None);
    let servos = bench.servos.borrow();
    let used: Vec<usize> = (0..256).filter(|i| servos.instructions[*i] > 0).collect();
    assert_eq!(used, [0x01, 0x02, 0x03, 0x82], "ping, read, write and Sync Read");
    assert!(servos.torque_off >= 2 * SERVOS && servos.torque_on == 2 * SERVOS);
}

#[test]
fn a_usb_port_that_left_the_bus_comes_back() {
    const PERIOD: u64 = Reconnect::PERIOD_NS;
    let mut port = Reconnect::new();
    assert!(port.is_due(0));
    port.tried(5, true);
    assert_eq!(port.due_ns(), None);
    assert!(!port.polled(10, Ok(()), true) && !port.polled(10, Err(Error::Transfer { endpoint: 1, status: 0 }), true) && !port.is_due(u64::MAX));
    // It tells once, whichever poll that was, and then says that all is well.
    assert!(port.polled(20, Err(Error::HaltTimeout), false));
    assert!(!port.polled(30, Ok(()), false));
    assert_eq!(port.due_ns(), Some(20 + PERIOD));
    assert!(!port.is_due(19 + PERIOD) && port.is_due(20 + PERIOD));
    port.tried(40 + PERIOD, false);
    assert!(!port.is_due(39 + 2 * PERIOD) && port.is_due(40 + 2 * PERIOD));
    // Or it never tells.
    port.tried(0, true);
    assert!(port.polled(1, Err(Error::Transfer { endpoint: 1, status: 0 }), false) && port.is_due(1 + PERIOD));
}

#[test]
fn a_late_or_empty_part_does_not_end_a_newer_picture() {
    let part = |id: u32, total: u32, at: u32, bytes: &[u8]| {
        let mut header = [0; fragment::HEADER];
        fragment::put_header(&mut header, id, total, at);
        [&header, bytes].concat()
    };
    let mut room = [0; 8];
    for (id, late) in [(5, 4), (0, u32::MAX), (u32::MAX, u32::MAX - 1)] {
        let mut picture = Reassembler::new(&mut room);
        assert_eq!(picture.push(&part(id, 4, 0, b"ab")), None);
        let newer = id.wrapping_add(1);
        for other in [part(late, 2, 0, b"xy"), part(late, 4, 2, b"xy"), part(newer, 0, 0, b""), part(newer, 4, 0, b""), part(newer, 0, 0, b"x"),
            part(newer, 2, 0, b"xyz"), part(id, 4, 2, b"")] {
            assert_eq!(picture.push(&other), None, "{other:?}");
        }
        assert_eq!(picture.push(&part(id, 4, 2, b"cd")), Some(&b"abcd"[..]));
        // A newer one does.
        assert_eq!(picture.push(&part(id, 4, 0, b"ab")), None);
        assert_eq!(picture.push(&part(newer, 2, 0, b"xy")), Some(&b"xy"[..]));
        // With nothing under way any more, an older one is still too late, and the same one is not.
        for older in [id, late] {
            assert_eq!(picture.push(&part(older, 2, 0, b"ab")), None, "{older} after {newer}");
        }
        assert_eq!(picture.push(&part(newer, 2, 0, b"xy")), Some(&b"xy"[..]));
    }
}

#[test]
fn without_a_body_imu_it_holds_and_never_balances() {
    let mut parts = Parts::new();
    let mut bench = parts.bench(Config::default(), false);
    bench.steps(2, None);
    bench.say(Message::Enable);
    bench.steps(60, None);
    assert_eq!((bench.state().mode, bench.limited_by()), (WireMode::Idle, "not_upright"));
    bench.say(Message::Skill(SkillRequest::StandUp));
    bench.say(Message::Drive([0.1, 0.0, 0.0]));
    bench.steps(2, None);
    let bit = |kind: u8| 1 << (kind - kind::INIT);
    assert_eq!(bench.refused, bit(kind::SKILL) | bit(kind::DRIVE));
}

/// Sees somebody in every picture.
struct Somebody;
impl FaceFinder for Somebody {
    fn find(&mut self, _: &[u8], _: &[u8], _: usize, _: usize) -> Faces {
        [FaceBox { x1: 0.4, y1: 0.3, x2: 0.6, y2: 0.7, score: 0.9 }].into_iter().collect()
    }
}

#[test]
fn whoever_calls_while_it_gets_up_is_refused() {
    let (frames, mic) = (Box::new(FrameTap::new()), MicTap::new());
    let mut parts = Parts::new();
    let mut bench = parts.bench(Config::default(), true);
    let mut watcher = Watcher::new(Somebody, bench.eyes.take().unwrap(), &frames, &mic).ok().unwrap();
    let mut call = |bench: &mut Bench| {
        let (y, uv) = ([90; 64 * 48], [128; 64 * 24]);
        assert!(frames.offer((bench.now_us / 1000) as u32, &Nv12 { y: &y, uv: &uv, width: 64, height: 48, y_stride: 64, uv_stride: 64 }));
        watcher.look().unwrap();
        bench.say(Message::WakeScan);
        bench.steps(1, None);
        let policy = bench.state().telemetry.policy_mode;
        (bench.state().mode, policy.as_str().to_string(), std::mem::take(&mut bench.refused))
    };
    bench.steps(2, None);
    bench.say(Message::Skill(SkillRequest::StandUp));
    let ticks = (0..200).find(|_| { bench.steps(1, None); bench.state().telemetry.policy_mode.as_str() == "stand_up" });
    assert!(ticks.is_some(), "{}", bench.limited_by());
    // The picture of the first call is there when the second one comes.
    for _ in 0..2 { assert_eq!(call(&mut bench), (WireMode::Stand, "stand_up".into(), 1 << (kind::WAKE_SCAN - kind::INIT))); }
    bench.steps(60, None);
    call(&mut bench);
    assert_eq!(call(&mut bench), (WireMode::Stand, "walk".into(), 0));
}

#[test]
fn without_a_motion_core_commands_are_refused_and_do_not_wait_for_one() {
    let mut bridge = Bridge::new();
    let mut parts = Parts::new();
    let mut bench = parts.bench(Config::default(), true);
    let (io, _end) = bridge.split();
    bench.io = IoCore::new(io);
    for message in [Message::Init, Message::Drive([0.1; 3]), Message::Quack, Message::RequestCamera, Message::RequestH264, Message::Speaker24k(&[[1, 2]]), Message::HushSpeaker, Message::Listen(true), Message::Flashlight([9; 3])] {
        bench.say(message);
        bench.poll();
        bench.listen();
    }
    let bit = |kind: u8| 1u32 << (kind - kind::INIT);
    let refused = [kind::INIT, kind::DRIVE, kind::QUACK, kind::REQUEST_CAMERA, kind::REQUEST_H264, kind::SPEAKER, kind::HUSH_SPEAKER, kind::LISTEN, kind::FLASHLIGHT].map(bit).iter().sum();
    assert_eq!((bench.refused, bench.state), (refused, None));
}

#[test]
fn frames_that_are_not_for_the_duck_are_counted_and_dropped() {
    let mut datagram = [0; 64];
    let len = Message::Init.encode_into(&mut datagram).unwrap();
    let (good, size) = udp(&HOST, &datagram[..len]);
    let good = &good[..size];
    let from = |source: Endpoint| udp(&source, b"")
        .0[..60].to_vec();
    let to = |target: Endpoint| {
        let mut frame = [0; net::ETH_MAX_FRAME];
        let len = build_udp(&mut frame, &HOST, &target, 1, b"").unwrap();
        frame[..len].to_vec()
    };
    let patched = |at: usize, bytes: &[u8]| {
        let mut frame = good.to_vec();
        frame[at..at + bytes.len()].copy_from_slice(bytes);
        frame
    };
    let arp = |sender: Endpoint, ethernet: [u8; 6]| {
        let mut frame = [0; 60];
        build_arp(&mut frame, net::ARP_OP_REQUEST, &sender, &Endpoint::new([0; 6], DUCK.ip, 0)).unwrap();
        frame[6..12].copy_from_slice(&ethernet);
        frame.to_vec()
    };
    let nobody = |mac: [u8; 6]| Endpoint { mac, ip: [0; 4], ..HOST };
    let count: [(Vec<u8>, fn(&NetCounters) -> u32, &str); 24] = [
        (vec![], |c| c.truncated, "nothing"),
        (good[..13].to_vec(), |c| c.truncated, "a cut Ethernet header"),
        (good[..30].to_vec(), |c| c.truncated, "a cut IPv4 header"),
        (good[..41].to_vec(), |c| c.truncated, "a cut UDP header"),
        ([good, &[0; 1500]].concat(), |c| c.oversize, "too long"),
        (patched(40, &[0, 0]), |c| c.bad_checksum, "no UDP checksum"),
        (patched(43, &[1]), |c| c.bad_checksum, "a changed payload"),
        (patched(22, &[1]), |c| c.bad_checksum, "a changed IPv4 header"),
        (patched(0, &[0xff; 6]), |c| c.not_ours, "a broadcast datagram"),
        (patched(12, &[0x86, 0xdd]), |c| c.not_ours, "IPv6"),
        (to(Endpoint { port: 7789, ..DUCK }), |c| c.not_ours, "another port"),
        (to(Endpoint { ip: [192, 0, 2, 9], ..DUCK }), |c| c.not_ours, "another address"),
        (from(Endpoint { ip: [192, 0, 2, 255], ..HOST }), |c| c.bad_source, "from the broadcast address"),
        (from(Endpoint { ip: DUCK.ip, ..HOST }), |c| c.bad_source, "from our own address"),
        (from(Endpoint { ip: [198, 51, 100, 1], ..HOST }), |c| c.bad_source, "from another network"),
        (from(Endpoint { mac: [3, 0, 0, 0, 0, 1], ..HOST }), |c| c.bad_source, "from a group"),
        (from(Endpoint { mac: [0; 6], ..HOST }), |c| c.bad_source, "from no address"),
        (from(Endpoint { port: 0, ..HOST }), |c| c.bad_source, "from port 0"),
        (arp(HOST, OTHER.mac), |c| c.bad_source, "ARP in another's name"),
        (arp(Endpoint { mac: [0xff; 6], ..HOST }, [0xff; 6]), |c| c.bad_source, "ARP from everyone"),
        (arp(nobody(HOST.mac), OTHER.mac), |c| c.bad_source, "a probe in another's name"),
        (arp(nobody([0; 6]), [0; 6]), |c| c.bad_source, "a probe from no address"),
        (arp(nobody(DUCK.mac), DUCK.mac), |c| c.bad_source, "a probe from our own address"),
        (arp(nobody([3, 0, 0, 0, 0, 1]), [3, 0, 0, 0, 0, 1]), |c| c.bad_source, "a probe from a group"),
    ];
    for (frame, counter, what) in count {
        let mut parts = Parts::new();
        let mut bench = parts.bench(Config::default(), true);
        // The simulated queue is wider than a frame, as the oversized one needs.
        assert!(bench.cable.to_duck.push(&frame));
        bench.poll();
        assert_eq!((counter(&bench.link.counters), bench.link.counters.datagrams, bench.cable.to_host.count), (1, 0, 0), "{what}");
        assert!(!bench.io.is_driven(), "{what}");
    }
    // Who looks for a free address learns that ours is taken.
    let mut parts = Parts::new();
    let mut bench = parts.bench(Config::default(), true);
    bench.cable.to_duck.push(&arp(nobody(HOST.mac), HOST.mac));
    bench.poll();
    assert_eq!((bench.link.counters.answered, bench.cable.to_host.count), (1, 1));
    for (args, valid) in [("duck.ip=192.0.2.0/24", false), ("duck.ip=192.0.2.9", false), ("duck.port=0", false), ("duck.ip=127.0.0.1/8", false), ("x duck.ip=192.0.2.9/28 duck.port=9", true)] {
        assert_eq!(NetConfig::from_args(DUCK.mac, args).is_some(), valid, "{args}");
    }
}

#[test]
fn damaged_input_moves_nothing_and_stops_nothing() {
    let mut parts = Parts::new();
    let mut bench = parts.bench(Config::default(), true);
    bench.steps(1, Some(Message::Drive([0.0; 3])));
    let mut datagram = [0; 256];
    let mut len = 0;
    for message in [Message::Init, Message::Drive([0.3, 0.1, -0.2]), Message::Head([0.1; 4])] {
        len += message.encode_into(&mut datagram[len..]).unwrap();
    }
    let (frame, size) = udp(&HOST, &datagram[..len]);
    let messages = bench.io.counters.messages;
    // The checksums cover every bit from the IPv4 header on.
    for bit in 14 * 8..size * 8 {
        let mut damaged = frame;
        damaged[bit / 8] ^= 1 << (bit % 8);
        bench.cable.to_duck.push(&damaged[..size]);
        bench.poll();
    }
    for cut in 0..size {
        bench.cable.to_duck.push(&frame[..cut]);
        bench.poll();
    }
    assert_eq!(bench.io.counters.messages, messages);
    // Whole datagrams whose content is damaged, and plain noise.
    let mut state = 0x9e37_79b9u32;
    let mut random = || {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        state
    };
    let bad = bench.io.counters.bad_messages;
    for round in 0..20_000 {
        let mut noise = [0u8; DATAGRAM];
        let size = random() as usize % 200;
        noise[..size].iter_mut().for_each(|byte| *byte = random() as u8);
        if round % 2 == 0 {
            // A header that decodes, then too much, too little or nonsense.
            noise[..4].copy_from_slice(&[b'D', b'K', 2, kind::INIT + random() as u8 % 14]);
            noise[4..8].copy_from_slice(&(random() % 24).to_le_bytes());
        }
        if round % 4 == 3 {
            bench.cable.to_duck.push(&noise[..size]);
        } else {
            let (frame, len) = udp(&HOST, &noise[..size]);
            bench.cable.to_duck.push(&frame[..len]);
        }
        bench.poll();
        while bench.cable.to_host.pop().is_some() {}
        // Parts of pictures come from the network as well.
        let mut room = [0; 512];
        let mut parts = Reassembler::new(&mut room);
        noise[..4].copy_from_slice(b"DF\x01\0");
        parts.push(&noise[..size]);
    }
    assert!(bench.io.counters.bad_messages > bad + 10_000);
    // What was no noise by chance is over, and a good frame still gets through.
    bench.say(Message::EStop);
    bench.step();
    bench.say(Message::Init);
    bench.steps(10, None);
    assert_eq!(parts.servos.borrow().pushing(), SERVOS);
}

#[test]
fn one_drives_and_others_wait_for_their_turn() {
    let mut parts = Parts::new();
    let mut bench = parts.bench(Config::default(), true);
    bench.steps(2, Some(Message::Relax));
    bench.from(&OTHER, &Message::Init);
    bench.steps(10, None);
    assert_eq!((bench.io.counters.strangers, bench.state().mode), (1, WireMode::Limp));
    // The cable goes out, and with it the driver.
    bench.cable.up = false;
    bench.poll();
    assert!(!bench.io.is_driven());
    bench.cable.up = true;
    bench.from(&OTHER, &Message::Relax);
    let Ok(Packet::Udp { dst, .. }) = parse_frame({
        bench.now_us += TICK_US;
        let now_us = bench.now_us;
        bench.motion.tick(|| now_us);
        bench.poll();
        bench.cable.to_host.pop().unwrap()
    }) else { panic!("no state") };
    assert_eq!(dst, OTHER);
}

#[test]
fn sound_and_pictures_arrive_whole() {
    let mut parts = Parts::new();
    let mut bench = parts.bench(Config::default(), true);
    let (mic, speaker) = (PcmRing::<1024>::new(), PcmRing::<1024>::new());
    let mut recorded = mic.producer().unwrap();
    let mut played = speaker.consumer().unwrap();
    let mut audio = RingAudio { mic: mic.consumer(), speaker: speaker.producer() };
    let mut camera = Pattern { size: [64, 48], held: false };
    // Nobody listened to the first samples.
    recorded.push((0..500).map(|_| -1));
    bench.poll_with(&mut audio, &mut camera);
    let mut datagram = [0; DATAGRAM];
    let mut len = Message::RequestCamera.encode_into(&mut datagram).unwrap();
    len += Message::Listen(true).encode_into(&mut datagram[len..]).unwrap();
    let (frame, len) = udp(&HOST, &datagram[..len]);
    bench.cable.to_duck.push(&frame[..len]);
    recorded.push(0..700);
    let mut room = vec![0; 64 * 48 * 3 + 12];
    let mut picture = Reassembler::new(&mut room);
    let (mut heard, mut seen, before) = (0, false, COUNT.get());
    for _ in 0..4 {
        bench.poll_with(&mut audio, &mut camera);
        while let Some(frame) = bench.cable.to_host.pop() {
            let Ok(Packet::Udp { payload, .. }) = parse_frame(frame) else { panic!("no datagram") };
            if Reassembler::is_part(payload) {
                let Some(message) = picture.push(payload) else { continue };
                let Ok(Some((Message::Camera { width: 64, height: 48, rgb }, _))) = Message::decode(message) else { panic!("no picture") };
                assert!(rgb.iter().enumerate().all(|(i, byte)| *byte == i as u8));
                seen = true;
            } else if let Ok(Some((Message::Mic16k(pcm), _))) = Message::decode(payload) {
                assert!(pcm.iter().enumerate().all(|(i, s)| i16::from_le_bytes(*s) == (heard * FRAME_SAMPLES + i) as i16));
                heard += 1;
            }
        }
    }
    assert_eq!((heard, seen, camera.held, bench.io.counters.pictures, COUNT.get() - before), (2, true, false, 1, 0));

    // A tone at 24 kHz comes out at 16 kHz, and one that 16 kHz cannot carry does not.
    for (hz, loud) in [(1000.0, 9_900..10_100), (10_000.0, 0..20)] {
        let tone: Vec<[u8; 2]> = (0..600).map(|i| ((f64::from(i) * hz / 24_000.0 * std::f64::consts::TAU).sin() * 10_000.0) as i16).map(i16::to_le_bytes).collect();
        let len = Message::Speaker24k(&tone).encode_into(&mut datagram).unwrap();
        let (frame, len) = udp(&HOST, &datagram[..len]);
        bench.cable.to_duck.push(&frame[..len]);
        bench.poll_with(&mut audio, &mut camera);
        assert_eq!(played.len(), 400);
        let mut peak = 0;
        played.read_exact(400, |i, s| if i > 40 { peak = peak.max(i32::from(s)) });
        assert!(loud.contains(&peak), "{hz} Hz: {peak}");
    }
}

/// Polls so many times and reads the cable each time. Returns the H.264 pictures that came, their times and whether each
/// is a key frame, and how many states. Everything in the pictures is checked. `camera`: its pictures are left out.
fn films(bench: &mut Bench, camera: &mut impl CameraStream, film: &mut Film, picture: &mut Reassembler, polls: usize) -> ([Option<(u32, bool)>; 2], usize) {
    let (mut seen, mut count, mut states) = ([None; 2], 0, 0);
    for _ in 0..polls {
        bench.film(camera, film);
        while let Some(frame) = bench.cable.to_host.pop() {
            let Ok(Packet::Udp { payload, .. }) = parse_frame(frame) else { panic!("no datagram") };
            if !Reassembler::is_part(payload) {
                states += usize::from(matches!(Message::decode(payload), Ok(Some((Message::State(_), _)))));
                continue;
            }
            let Some(message) = picture.push(payload) else { continue };
            if let Ok(Some((Message::H264 { width: 640, height: 360, flags, pts_ms, annex_b }, _))) = Message::decode(message) {
                assert!(annex_b.iter().enumerate().all(|(i, byte)| *byte == (pts_ms as usize + i) as u8));
                seen[count] = Some((pts_ms, flags == duck_ctl::wire::H264_KEY));
                count += 1;
            }
        }
    }
    (seen, states)
}

#[test]
fn h264_is_streamed_while_it_is_asked_for() {
    let mut parts = Parts::new();
    let mut bench = parts.bench(Config::default(), true);
    let mut room = vec![0; 1 << 16];
    let mut picture = Reassembler::new(&mut room);
    let shot = |pts_ms: u32, len: usize, keyframe: bool| H264Meta { width: 640, height: 360, len, pts_ms, keyframe };
    let mut film = Film::default();
    film.frames.extend([shot(1, 900, false), shot(2, 20_480, true), shot(3, 900, false), shot(4, 1, false)]);
    bench.film(&mut NoCamera, &mut film);
    assert_eq!((film.keys_asked, film.frames.len()), (0, 4), "nobody asked");

    // What builds on pictures that the driver never saw is left out. The state does not wait for a key frame, of
    // which this cable takes half at a time.
    bench.hand_over(Message::RequestH264);
    let before = COUNT.get();
    assert_eq!(films(&mut bench, &mut NoCamera, &mut film, &mut picture, 1), ([None; 2], 0));
    assert_eq!((film.keys_asked, film.frames.len()), (1, 3));
    assert_eq!(films(&mut bench, &mut NoCamera, &mut film, &mut picture, 1), ([None; 2], 0));
    assert!(film.held);
    bench.now_us += TICK_US;
    let now_us = bench.now_us;
    bench.motion.tick(|| now_us);
    assert_eq!(films(&mut bench, &mut NoCamera, &mut film, &mut picture, 1), ([Some((2, true)), None], 1));
    assert_eq!(films(&mut bench, &mut NoCamera, &mut film, &mut picture, 2).0, [Some((3, false)), Some((4, false))]);
    assert_eq!((COUNT.get() - before, film.held, bench.io.counters.h264_frames, film.keys_asked), (0, false, 3, 1));

    // A camera picture on its way is finished first, and the two do not mix.
    let mut camera = Pattern { size: [64, 48], held: false };
    film.frames.push_back(shot(5, 3000, false));
    bench.hand_over(Message::RequestCamera);
    assert_eq!(films(&mut bench, &mut camera, &mut film, &mut picture, 1).0, [None; 2]);
    assert!(camera.held && !film.held);
    assert_eq!(films(&mut bench, &mut camera, &mut film, &mut picture, 2).0, [Some((5, false)), None]);
    assert_eq!(bench.io.counters.pictures, 1);

    // One that is too long to send is left out, and what builds on it.
    film.frames.extend([shot(6, 1 << 20, false), shot(7, 9, false), shot(8, 9, true)]);
    assert_eq!(films(&mut bench, &mut NoCamera, &mut film, &mut picture, 3).0, [Some((8, true)), None]);
    assert_eq!((bench.io.counters.h264_dropped, film.keys_asked), (1, 2));

    // Asked for again and again it goes on, and a key frame is asked for each second.
    for _ in 0..6 {
        bench.now_us += 500_000;
        bench.hand_over(Message::RequestH264);
        bench.film(&mut NoCamera, &mut film);
    }
    assert_eq!(film.keys_asked, 5);
    // It ends 2 s after the last time, though the driver is still there, and begins anew with a key frame.
    for _ in 0..4 {
        bench.now_us += 500_000;
        bench.hand_over(Message::EStop);
        bench.film(&mut NoCamera, &mut film);
    }
    let asked = film.keys_asked;
    film.frames.extend([shot(9, 9, false), shot(10, 9, true)]);
    assert_eq!(films(&mut bench, &mut NoCamera, &mut film, &mut picture, 3).0, [None; 2]);
    assert_eq!((film.frames.len(), bench.io.is_driven()), (2, true));
    bench.hand_over(Message::RequestH264);
    assert_eq!(films(&mut bench, &mut NoCamera, &mut film, &mut picture, 2).0, [Some((10, true)), None]);
    assert_eq!(film.keys_asked, asked + 1);
}

#[test]
fn a_host_that_reads_no_h264_picture_keeps_none_from_the_next_driver() {
    let mut parts = Parts::new();
    let mut bench = parts.bench(Config::default(), true);
    let mut film = Film::default();
    film.frames.extend([(1, true), (2, false)].map(|(pts_ms, keyframe)| H264Meta { width: 640, height: 360, len: 400_000, pts_ms, keyframe }));
    bench.hand_over(Message::RequestH264);
    // The cable takes only so much of it, and the picture waits.
    (0..40).for_each(|_| bench.film(&mut NoCamera, &mut film));
    assert!(film.held && bench.io.counters.h264_frames == 0);
    bench.now_us += 2_000_000;
    bench.film(&mut NoCamera, &mut film);
    assert!(!film.held && !bench.io.is_driven() && bench.io.counters.h264_dropped == 1);
    bench.hand_over(Message::RequestH264);
    bench.film(&mut NoCamera, &mut film);
    assert_eq!((film.keys_asked, film.frames.len()), (2, 0), "the rest of the old pictures is of no use");
}

/// A microphone that always has the next 20 ms, and writes down when it was opened and closed.
#[derive(Default)]
struct Ear {
    is_there: bool,
    orders: Vec<bool>,
    read: usize,
    discarded: usize,
}
impl AudioStream for Ear {
    fn read_mic(&mut self, out: &mut [i16; FRAME_SAMPLES]) -> bool {
        self.read += 1;
        out.fill(self.read as i16);
        self.read % 2 == 1
    }
    fn discard_mic(&mut self) {
        self.discarded += 1;
    }
    fn has_mic(&self) -> bool {
        self.is_there
    }
    fn set_listening(&mut self, on: bool) {
        self.orders.push(on);
    }
    fn has_speaker(&self) -> bool {
        false
    }
    fn play(&mut self, _: &[i16]) -> usize {
        0
    }
}

#[test]
fn the_microphone_is_open_only_for_a_driver_that_listens() {
    let mut parts = Parts::new();
    let mut bench = parts.bench(Config::default(), true);
    /// Says it, and returns the flags of the state that came, how many frames of sound, and the refusals.
    fn tell(bench: &mut Bench, ear: &mut Ear, host: &Endpoint, messages: &[Message]) -> (Option<u8>, usize, Vec<u8>) {
        let (mut datagram, mut len) = ([0; DATAGRAM], 0);
        for message in messages {
            len += message.encode_into(&mut datagram[len..]).unwrap();
        }
        let (frame, len) = udp(host, &datagram[..len]);
        assert!(bench.cable.to_duck.push(&frame[..len]));
        bench.now_us += TICK_US;
        let now_us = bench.now_us;
        bench.motion.tick(|| now_us);
        bench.poll_with(ear, &mut NoCamera);
        let (mut flags, mut frames, mut refused) = (None, 0, vec![]);
        while let Some(frame) = bench.cable.to_host.pop() {
            let Ok(Packet::Udp { payload, .. }) = parse_frame(frame) else { continue };
            match Message::decode(payload).unwrap().unwrap().0 {
                Message::State(_) => flags = Some(payload[duck_ctl::wire::STATE_FLAGS_OFFSET] & duck_ctl::wire::FLAG_OFFERS_MIC),
                Message::Mic16k(pcm) => frames += usize::from(pcm.len() == FRAME_SAMPLES),
                Message::Refused(kind) => refused.push(kind),
                other => panic!("{other:?}"),
            }
        }
        (flags, frames, refused)
    }
    // Without one the driver hears so. To close it is no wish that could be refused.
    let mut ear = Ear::default();
    assert_eq!(tell(&mut bench, &mut ear, &HOST, &[Message::Listen(false)]), (Some(0), 0, vec![]));
    assert_eq!(tell(&mut bench, &mut ear, &HOST, &[Message::Listen(true)]), (Some(0), 0, vec![kind::LISTEN]));
    assert!(ear.orders.is_empty() && ear.read == 0);

    ear.is_there = true;
    let offers = Some(duck_ctl::wire::FLAG_OFFERS_MIC);
    assert_eq!(tell(&mut bench, &mut ear, &HOST, &[]), (offers, 0, vec![]), "it is there, and nobody listens");
    assert!(ear.orders.is_empty() && ear.read == 0 && ear.discarded > 0);
    assert_eq!(tell(&mut bench, &mut ear, &HOST, &[Message::Listen(true)]), (offers, 1, vec![]));
    // A driver that is not sure says it again. A stop is about the legs.
    assert_eq!(tell(&mut bench, &mut ear, &HOST, &[Message::Listen(true), Message::EStop]), (offers, 1, vec![]));
    // Nobody else opens or closes it.
    assert_eq!(tell(&mut bench, &mut ear, &OTHER, &[Message::Listen(false)]), (offers, 1, vec![]));
    assert_eq!(ear.orders, [true]);
    let discarded = ear.discarded;
    assert_eq!(tell(&mut bench, &mut ear, &HOST, &[Message::Listen(false)]), (offers, 0, vec![]));
    assert!(ear.orders == [true, false] && ear.discarded > discarded);

    // The cable goes, the driver falls silent, or another one takes over from it.
    tell(&mut bench, &mut ear, &HOST, &[Message::Listen(true)]);
    bench.cable.up = false;
    bench.poll_with(&mut ear, &mut NoCamera);
    bench.cable.up = true;
    assert_eq!(ear.orders[2..], [true, false]);
    tell(&mut bench, &mut ear, &HOST, &[Message::Listen(true)]);
    bench.now_us += io::SESSION_US + 1;
    bench.poll_with(&mut ear, &mut NoCamera);
    bench.poll_with(&mut ear, &mut NoCamera);
    assert!(ear.orders[4..] == [true, false] && !bench.io.is_driven(), "once");
    tell(&mut bench, &mut ear, &HOST, &[Message::Listen(true)]);
    bench.now_us += io::SESSION_US + 1;
    assert_eq!(tell(&mut bench, &mut ear, &OTHER, &[Message::Relax]).1, 0);
    assert_eq!(ear.orders[6..], [true, false], "the next driver has to ask for itself");
}

/// A speaker that writes down what it is told.
#[derive(Default)]
struct Mouth {
    is_there: bool,
    said: Vec<i16>,
    /// What had been said by each hush.
    hushed_at: Vec<usize>,
}
impl AudioStream for Mouth {
    fn read_mic(&mut self, _: &mut [i16; FRAME_SAMPLES]) -> bool {
        false
    }
    fn discard_mic(&mut self) {}
    fn has_speaker(&self) -> bool {
        self.is_there
    }
    fn play(&mut self, samples: &[i16]) -> usize {
        self.said.extend(samples);
        samples.len()
    }
    fn hush_speaker(&mut self) {
        self.hushed_at.push(self.said.len());
    }
}

#[test]
fn a_speaker_is_announced_and_hushed_by_every_end_of_the_talk() {
    let mut parts = Parts::new();
    let mut bench = parts.bench(Config::default(), true);
    bench.steps(2, None);
    bench.say(Message::Relax);
    bench.step();
    assert!(!bench.state().has_speaker);
    let mut mouth = Mouth { is_there: true, ..Mouth::default() };
    let speech = [1000i16.to_le_bytes(); 480];
    fn tell(bench: &mut Bench, mouth: &mut Mouth, host: &Endpoint, messages: &[Message]) {
        let (mut datagram, mut len) = ([0; DATAGRAM], 0);
        for message in messages {
            len += message.encode_into(&mut datagram[len..]).unwrap();
        }
        let (frame, len) = udp(host, &datagram[..len]);
        assert!(bench.cable.to_duck.push(&frame[..len]));
        bench.poll_with(mouth, &mut NoCamera);
    }
    // The motion core does not know of it, and the state tells it all the same.
    bench.motion.tick(|| bench.now_us);
    bench.poll_with(&mut mouth, &mut NoCamera);
    bench.listen();
    assert!(bench.state().has_speaker);

    tell(&mut bench, &mut mouth, &HOST, &[Message::Speaker24k(&speech)]);
    assert_eq!((mouth.said.len(), mouth.said[319]), (320, 1000));
    // The next word starts from silence, as the first did.
    tell(&mut bench, &mut mouth, &HOST, &[Message::HushSpeaker, Message::Speaker24k(&speech)]);
    assert_eq!((&mouth.hushed_at[..], mouth.said.len()), (&[320][..], 640));
    assert_eq!(mouth.said[..320], mouth.said[320..]);
    tell(&mut bench, &mut mouth, &HOST, &[Message::EStop]);
    tell(&mut bench, &mut mouth, &OTHER, &[Message::EStop]);
    assert_eq!(mouth.hushed_at, [320, 640, 640], "anyone may stop it");
    bench.listen();
    assert_eq!(bench.refused & (1 << (kind::HUSH_SPEAKER - kind::INIT)), 0);
    // The driver leaves.
    bench.cable.up = false;
    bench.poll_with(&mut mouth, &mut NoCamera);
    bench.poll_with(&mut mouth, &mut NoCamera);
    assert_eq!(mouth.hushed_at, [320, 640, 640, 640], "once");
}

#[test]
fn a_host_that_does_not_read_costs_sound_and_never_a_step() {
    let mut parts = Parts::new();
    let mut bench = parts.bench(Config::default(), true);
    bench.walk();
    let (mic, speaker) = (PcmRing::<1024>::new(), PcmRing::<256>::new());
    let mut recorded = mic.producer().unwrap();
    let mut audio = RingAudio { mic: mic.consumer(), speaker: speaker.producer() };
    let mut camera = Pattern { size: [320, 240], held: false };
    let mut datagram = [0; DATAGRAM];
    let mut len = Message::Drive([0.3, 0.0, 0.0]).encode_into(&mut datagram).unwrap();
    len += Message::RequestCamera.encode_into(&mut datagram[len..]).unwrap();
    len += Message::Listen(true).encode_into(&mut datagram[len..]).unwrap();
    len += Message::Speaker24k(&[[0; 2]; 480]).encode_into(&mut datagram[len..]).unwrap();
    let (frame, len) = udp(&HOST, &datagram[..len]);
    let before = COUNT.get();
    for _ in 0..50 {
        recorded.push((0..320).map(|_| 5));
        bench.cable.to_duck.push(&frame[..len]);
        bench.now_us += TICK_US;
        let now_us = bench.now_us;
        bench.motion.tick(|| now_us);
        bench.poll_with(&mut audio, &mut camera);
    }
    assert_eq!(COUNT.get() - before, 0);
    let counters = bench.io.counters;
    assert!(counters.mic_dropped > 40 && counters.speaker_dropped > 15_000 && camera.held, "{counters:?}");
    // Once the host reads again it gets the newest state, and no step was missed meanwhile.
    while bench.cable.to_host.pop().is_some() {}
    bench.say(Message::Drive([0.3, 0.0, 0.0]));
    bench.step();
    assert_eq!((bench.state().mode, bench.state().missed_ticks), (WireMode::Walk, 0));
    // The driver leaves in the middle of a picture.
    bench.cable.up = false;
    bench.poll_with(&mut audio, &mut camera);
    assert!(!camera.held);
}

/// Sectors of 512 bytes, each read noted.
struct Disk {
    bytes: Vec<u8>,
    broken: bool,
}
impl BlockReader for Disk {
    type Error = &'static str;
    fn sector_size(&self) -> u32 {
        512
    }
    fn sector_count(&self) -> u64 {
        self.bytes.len() as u64 / 512
    }
    fn read_sectors(&mut self, first: u64, out: &mut [u8]) -> Result<(), Self::Error> {
        assert_eq!(out.len() % 512, 0);
        out.copy_from_slice(&self.bytes[first as usize * 512..][..out.len()]);
        if self.broken { Err("broken") } else { Ok(()) }
    }
}

#[test]
fn policies_come_from_a_file_and_only_if_they_fit() {
    let good = policy(61, 14);
    let sectors = good.len().div_ceil(512);
    // The second half of the file lies before the first.
    let mut bytes = vec![0xaa; 512 * (sectors + 10)];
    let (front, back) = good.split_at(1024);
    bytes[5 * 512 + 512 * (sectors - 2)..][..1024].copy_from_slice(front);
    bytes[3 * 512..][..back.len()].copy_from_slice(back);
    let mut disk = Disk { bytes, broken: false };
    let extents = [Extent { first: sectors as u64 + 3, sectors: 2 }, Extent { first: 3, sectors: sectors as u32 - 2 }];
    let file = FileSlice { extents: &extents, len: good.len() };
    let mut room = vec![0; 512 * sectors + 100];
    let mut store = PolicyStore::new(&mut room);
    let walk = PolicyStore::slot_of("velstand.onnx").unwrap();
    assert_eq!((walk, PolicyStore::slot_of("standup"), PolicyStore::slot_of("dance")), (PolicySlot::Walk, Some(PolicySlot::StandUp), None));
    let far = [Extent { first: u64::MAX, sectors: sectors as u32 }];
    let past = [Extent { first: 11, sectors: sectors as u32 }];
    for bad in [&[][..], &extents[..1], &far, &past] {
        assert_eq!(store.add_file(walk, "x", &mut disk, &FileSlice { extents: bad, len: good.len() }), Err(LoadError::BadExtents));
    }
    disk.broken = true;
    assert_eq!(store.add_file(walk, "x", &mut disk, &file), Err(LoadError::Device("broken")));
    disk.broken = false;
    // A cut file is no policy, and its memory is free again.
    assert!(matches!(store.add_file(walk, "x", &mut disk, &FileSlice { len: good.len() - 1, ..file }), Err(LoadError::Policy(_))));
    assert_eq!(store.add_file(walk, "velstand", &mut disk, &file), Ok(()));
    assert_eq!(store.add_file(walk, "walk", &mut disk, &file), Err(LoadError::SlotTaken));
    assert_eq!(store.add_file(PolicySlot::StandUp, "standup", &mut disk, &file), Err(LoadError::NoRoom(512 * sectors)));
    assert_eq!(PolicyStore::check(&good), Ok(()));
    for (inputs, outputs, expected, got) in [(60, 14, 61, 60), (61, 15, 14, 15)] {
        let wrong = policy(inputs, outputs);
        assert_eq!(PolicyStore::check(&wrong), Err(LoadError::Policy(PolicyError::Shape { expected, got })));
        let mut store = PolicyStore::new(&mut []);
        assert_eq!(store.add(PolicySlot::StandUp, "standup", &wrong), Err(LoadError::Policy(PolicyError::Shape { expected, got })));
    }
}

#[test]
fn the_console_answers() {
    let mut parts = Parts::new();
    parts.senses.set(Senses { button_down: false, soc_temp_mc: Some(51_250) });
    let mut bench = parts.bench(Config::default(), true);
    let ask = |bench: &mut Bench, line: &str| {
        bench.cable.typed.extend(line.as_bytes());
        for _ in 0..12 {
            bench.io.poll_console(bench.now_us, &mut bench.cable, "Wi-Fi: no driver");
        }
        String::from_utf8(std::mem::take(&mut bench.cable.printed)).unwrap()
    };
    assert!(ask(&mut bench, "volts\r").contains("the motion core does not run"));
    bench.steps(3, None);
    let volts = ask(&mut bench, "volts\r");
    assert!(volts.starts_with("volts\r\n") && volts.matches("5.0 V\r\n").count() == SERVOS && volts.contains("mouth"), "{volts}");
    let temps = ask(&mut bench, "tempx\x7fs\n");
    assert!(temps.contains("left_hip_yaw 30.0 C") && temps.contains("mouth 44.0 C") && temps.contains("soc 51.2 C"), "{temps}");
    assert!(ask(&mut bench, "status\r").contains("Limp, limited by none, policy limp, supply 5.0 V"));
    assert!(ask(&mut bench, "wifi\r").contains("Wi-Fi: no driver"));
    assert!(ask(&mut bench, &["x".repeat(200), "\r".into()].concat()).contains("status volts temps estop wifi"));
    assert!(ask(&mut bench, "estop\r").contains("stopping"));
    bench.steps(2, None);
    assert!(ask(&mut bench, "status\r").contains("EmergencyStop, limited by emergency_stop"));
}
