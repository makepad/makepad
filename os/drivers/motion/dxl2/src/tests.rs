use crate::crc::crc16;
use crate::packet::*;
use crate::xl330::*;
use crate::*;
use std::collections::VecDeque;
use std::vec::Vec;

fn hex(text: &str) -> Vec<u8> {
    text.split_whitespace().map(|byte| u8::from_str_radix(byte, 16).unwrap()).collect()
}

fn encoded(encode: impl FnOnce(&mut [u8]) -> Result<usize, DxlError>) -> Vec<u8> {
    let mut buf = [0; MAX_PACKET];
    let len = encode(&mut buf).unwrap();
    buf[..len].to_vec()
}

/// A packet built the slow way, to check the encoder and to play the servo.
fn packet(id: u8, body: &[u8]) -> Vec<u8> {
    let mut stuffed = Vec::new();
    for &byte in body {
        stuffed.push(byte);
        if stuffed.ends_with(&[0xff, 0xff, 0xfd]) {
            stuffed.push(0xfd);
        }
    }
    let mut out = HEADER.to_vec();
    out.push(id);
    out.extend((stuffed.len() as u16 + 2).to_le_bytes());
    out.extend(stuffed);
    out.extend(crc16(0, &out).to_le_bytes());
    out
}

fn status(id: u8, error: u8, data: &[u8]) -> Vec<u8> {
    packet(id, &[&[STATUS, error], data].concat())
}

/// The joined reply when `requested` devices were asked and these answered.
fn joined(requested: usize, devices: &[(u8, u8, &[u8])]) -> Vec<u8> {
    let mut out = fast_sync::preamble(requested, devices[0].2.len()).unwrap().to_vec();
    for (error, id, data) in devices {
        out.extend([*error, *id]);
        out.extend(*data);
        out.extend(crc16(0, &out).to_le_bytes());
    }
    out
}

// ---- Packets ----

#[test]
fn crc_check_value() {
    assert_eq!(crc16(0, b"123456789"), 0xfee8);
    assert_eq!(crc16(crc16(0, b"1234"), b"56789"), 0xfee8);
}

const STUFFED_WRITE: &str = "FF FF FD 00 01 0A 00 03 E0 00 FF FF FD FD 00 62 FA";

#[test]
fn documented_instructions() {
    let proof = SyncWriteAllowed::after_bench_check();
    let goals = [150u32.to_le_bytes(), 170u32.to_le_bytes()].concat();
    for (packet, bytes) in [
        (encoded(|b| encode_ping(b, 1)), "FF FF FD 00 01 03 00 01 19 4E"),
        (encoded(|b| encode_ping(b, BROADCAST)), "FF FF FD 00 FE 03 00 01 31 42"),
        (encoded(|b| encode_read(b, 1, 132, 4)), "FF FF FD 00 01 07 00 02 84 00 04 00 1D 15"),
        (encoded(|b| encode_write(b, 1, 116, &512u32.to_le_bytes())), "FF FF FD 00 01 09 00 03 74 00 00 02 00 00 CA 89"),
        (
            encoded(|b| encode_sync_read(b, SyncReadKind::Separate, 132, 4, &[1, 2])),
            "FF FF FD 00 FE 09 00 82 84 00 04 00 01 02 CE FA",
        ),
        (
            encoded(|b| encode_sync_read(b, SyncReadKind::Fast, 132, 4, &[3, 7, 4])),
            "FF FF FD 00 FE 0A 00 8A 84 00 04 00 03 07 04 20 F2",
        ),
        (
            encoded(|b| encode_sync_write(b, proof, 116, 4, &[1, 2], &goals)),
            "FF FF FD 00 FE 11 00 83 74 00 04 00 01 96 00 00 00 02 AA 00 00 00 82 87",
        ),
        (encoded(|b| encode_write(b, 1, 224, &[0xff, 0xff, 0xfd, 0])), STUFFED_WRITE),
    ] {
        assert_eq!(packet, hex(bytes));
    }
}

#[test]
fn documented_replies() {
    for (bytes, params) in [
        ("FF FF FD 00 01 07 00 55 00 06 04 26 65 5D", &[0, 0x06, 0x04, 0x26][..]),
        ("FF FF FD 00 01 08 00 55 00 A6 00 00 00 8C C0", &[0, 0xa6, 0, 0, 0]),
        ("FF FF FD 00 01 04 00 55 00 A1 0C", &[0]),
    ] {
        assert_eq!(decode(&mut hex(bytes)), Ok(Packet { id: 1, instruction: STATUS, params }));
    }
    let stuffed = decode(&mut hex(STUFFED_WRITE)).map(|p| p.params.to_vec());
    assert_eq!(stuffed, Ok(std::vec![0xe0, 0, 0xff, 0xff, 0xfd, 0]));
}

#[test]
fn stuffing_round_trips() {
    // Every mix of the pattern's bytes, also at the very end and back to back.
    for mix in 0..3usize.pow(8) {
        let data: Vec<u8> = (0..8).map(|i| [0xff, 0xfd, 0x00][mix / 3usize.pow(i) % 3]).collect();
        let mut bytes = encoded(|b| encode_write(b, 1, 0, &data));
        assert_eq!(bytes, packet(1, &[&[WRITE, 0, 0], &data[..]].concat()));
        assert!(!bytes[7..].windows(4).any(|w| w == HEADER));
        assert_eq!(decode(&mut bytes).unwrap().params[2..], data);
    }
}

#[test]
fn device_ids_are_checked() {
    let mut buf = [0; 64];
    for (id, error) in [(253, DxlError::InvalidId(253)), (255, DxlError::InvalidId(255)), (BROADCAST, DxlError::BroadcastForbidden)] {
        assert_eq!(encode_write(&mut buf, id, 64, &[0]), Err(error));
        assert_eq!(encode_read(&mut buf, id, 64, 1), Err(error));
        assert_eq!(encode_reboot(&mut buf, id), Err(error));
        assert_eq!(encode_sync_read(&mut buf, SyncReadKind::Fast, 64, 1, &[1, id]), Err(error));
        if id != BROADCAST {
            assert_eq!(encode_ping(&mut buf, id), Err(error));
            assert!(decode(&mut packet(id, &[STATUS, 0])).is_err());
        }
    }
    assert!(encode_write(&mut buf, MAX_ID, 64, &[0]).is_ok());
    assert_eq!(encode_sync_read(&mut buf, SyncReadKind::Fast, 64, 1, &[1, 1]), Err(DxlError::InvalidRequest));
    assert_eq!(encode_sync_read(&mut buf, SyncReadKind::Fast, 64, 1, &[]), Err(DxlError::InvalidRequest));
    assert_eq!(encode_write(&mut buf, 1, 64, &[0; 60]), Err(DxlError::BufferTooSmall));
}

#[test]
fn damage_costs_one_byte_of_search() {
    let good = status(2, 0, &[7]);
    // The length of this header claims most of the good packet, and its CRC then fails.
    let mut stream = hex("FF FF FD 00 01 0D 00 55 00");
    stream.extend(&good);
    assert_eq!(stream.len(), 7 + 0x0d + 1);
    assert_eq!(decode(&mut stream).unwrap(), Packet { id: 2, instruction: STATUS, params: &[0, 7] });
    // This one claims more than will ever come.
    let mut stream = [hex("FF FF FF FD 00 01 FF 00 55"), good.clone()].concat();
    assert_eq!(decode(&mut stream).unwrap().id, 2);
    let mut damaged = good.clone();
    damaged[9] ^= 1;
    assert_eq!(decode(&mut damaged), Err(DxlError::CrcMismatch));
    assert_eq!(decode(&mut good[..9].to_vec()), Err(DxlError::Timeout));
}

// ---- Joined replies ----

/// The manual's example reply. Its CRCs show that each covers the CRCs before it.
const MANUAL_JOINED: &str = "FF FF FD 00 FE 19 00 55 00 03 A6 00 00 00 84 08 00 07 1F 08 00 00 16 CA 00 04 FF 03 00 00 D1 9E";

#[test]
fn joined_reply_of_the_manual() {
    let reply = hex(MANUAL_JOINED);
    let positions: Vec<_> =
        fast_sync::blocks(&reply, &[3, 7, 4], 4).unwrap().map(|b| b.map(|b| (b.id, b.status, b.data[0], b.data[1]))).collect();
    assert_eq!(positions, [Ok((3, Status(0), 0xa6, 0)), Ok((7, Status(0), 0x1f, 8)), Ok((4, Status(0), 0xff, 3))]);
}

#[test]
fn joined_reply_is_not_unstuffed() {
    let (a, b) = ([0xff, 0xff, 0xfd, 0xfd, 0xff, 0xff], [0xfd, 0x00, 0xff, 0xff, 0xfd, 0x00]);
    let reply = joined(2, &[(0, 1, &a), (0x80, 2, &b)]);
    let blocks: Vec<_> = fast_sync::blocks(&reply, &[1, 2], 6).unwrap().map(Result::unwrap).collect();
    assert_eq!((blocks[0].data, blocks[1].data), (&a[..], &b[..]));
    assert!(blocks[1].status.alert() && blocks[1].status.check().is_ok());
}

#[test]
fn joined_reply_keeps_what_is_proven() {
    let reply = hex(MANUAL_JOINED);
    let read = |reply: &[u8], ids: &[u8]| -> Vec<Result<u8, DxlError>> {
        fast_sync::blocks(reply, ids, 4).unwrap().map(|b| b.map(|b| b.id)).collect()
    };
    let mut damaged = reply.clone();
    damaged[18] ^= 0x10;
    assert_eq!(read(&damaged, &[3, 7, 4]), [Ok(3), Err(DxlError::CrcMismatch)]);
    assert_eq!(read(&reply[..reply.len() - 1], &[3, 7, 4]), [Ok(3), Ok(7), Err(DxlError::Timeout)]);
    assert_eq!(read(&reply, &[3, 4, 7]), [Ok(3), Err(DxlError::UnexpectedReply)]);
    assert_eq!(fast_sync::blocks(&reply, &[3, 7], 4).unwrap_err(), DxlError::UnexpectedReply);
}

#[test]
fn sixteen_devices_need_264_bytes() {
    let devices: Vec<(u8, u8, &[u8])> = (1..=16).map(|id| (0, id, &[0; 12][..])).collect();
    let reply = joined(16, &devices);
    assert_eq!((reply.len(), reply[5], reply[6]), (264, 1, 1));
}

// ---- Bus ----

/// Servos on a wire. Each answers for itself, from its own control table.
#[derive(Default)]
struct Line {
    servos: Vec<Servo>,
    echo: bool,
    /// Comes before the next reply.
    noise: Vec<u8>,
    rx: VecDeque<u8>,
    /// A delayed reply. Arrives just after the next flush.
    late: Vec<u8>,
    /// Zeros without end instead of replies.
    babble: bool,
    /// How many of the next writes fail.
    failing_writes: usize,
    /// How many of the next flushes fail.
    failing_flushes: usize,
    /// The read fault that comes after this many bytes.
    read_fault_after: Option<usize>,
    /// How many more read faults follow that one.
    more_read_faults: usize,
    /// ID, instruction and parameters of everything sent.
    sent: Vec<(u8, u8, Vec<u8>)>,
    /// For each of those: the bytes still unread, and the longest silence heard since the last.
    before_send: Vec<(usize, u32)>,
    silence_us: u32,
}

#[derive(Clone)]
struct Servo {
    id: u8,
    table: [u8; 256],
    /// Never answers and never obeys.
    dead: bool,
    /// Refuses writes with this error.
    refuse: u8,
    /// Answers every read with this error byte.
    read_status: u8,
    /// Breaks the last CRC byte of every reply.
    garbled: bool,
}

impl Servo {
    fn new(id: u8) -> Self {
        let mut table = [0; 256];
        table[usize::from(TORQUE_ENABLE)] = 1;
        table[usize::from(SECONDARY_ID)] = 255;
        table[usize::from(PRESENT_POSITION)] = id;
        Self { id, table, dead: false, refuse: 0, read_status: 0, garbled: false }
    }

    fn torque(&self) -> u8 {
        self.table[usize::from(TORQUE_ENABLE)]
    }
}

impl HalfDuplexSerial for Line {
    type Error = ();

    fn write_all(&mut self, bytes: &[u8]) -> Result<(), ()> {
        if self.failing_writes > 0 {
            self.failing_writes -= 1;
            return Err(());
        }
        let mut copy = bytes.to_vec();
        let packet = decode(&mut copy).unwrap();
        self.sent.push((packet.id, packet.instruction, packet.params.to_vec()));
        self.before_send.push((self.rx.len(), std::mem::take(&mut self.silence_us)));
        if self.echo {
            self.rx.extend(bytes);
        }
        self.rx.extend(self.noise.drain(..));
        let p = packet.params;
        let word = |at: usize| usize::from(p[at]) | usize::from(p[at + 1]) << 8;
        if packet.instruction == SYNC_WRITE {
            let (addr, size) = (word(0), word(2));
            for item in p[4..].chunks_exact(size + 1) {
                for servo in self.servos.iter_mut().filter(|s| s.id == item[0] && !s.dead) {
                    servo.table[addr..addr + size].copy_from_slice(&item[1..]);
                }
            }
            return Ok(());
        }
        if packet.instruction == FAST_SYNC_READ {
            let (addr, size) = (word(0), word(2));
            let chain: Vec<_> = p[4..].iter().map_while(|id| self.servos.iter().find(|s| s.id == *id && !s.dead)).collect();
            let blocks: Vec<_> = chain.iter().map(|s| (s.read_status, s.id, &s.table[addr..addr + size])).collect();
            if !blocks.is_empty() {
                self.rx.extend(joined(p.len() - 4, &blocks));
            }
            return Ok(());
        }
        let ids = if packet.instruction == SYNC_READ { &p[4..] } else { std::slice::from_ref(&packet.id) };
        for id in ids {
            let Some(servo) = self.servos.iter_mut().find(|s| s.id == *id && !s.dead) else { continue };
            let mut reply = match packet.instruction {
                PING => status(*id, 0, &[0xb0, 0x04, 0x2e]),
                READ | SYNC_READ if servo.read_status & 0x7f != 0 => status(*id, servo.read_status, &[]),
                READ | SYNC_READ => status(*id, servo.read_status, &servo.table[word(0)..word(0) + word(2)]),
                WRITE | REBOOT if servo.refuse != 0 => status(*id, servo.refuse, &[]),
                WRITE => {
                    servo.table[word(0)..word(0) + p.len() - 2].copy_from_slice(&p[2..]);
                    status(*id, 0, &[])
                }
                REBOOT => status(*id, 0, &[]),
                other => panic!("instruction {other:#x} on the bus"),
            };
            if servo.garbled {
                *reply.last_mut().unwrap() ^= 0xff;
            }
            self.rx.extend(reply);
        }
        Ok(())
    }

    fn read_byte_timeout(&mut self, timeout_us: u32) -> Result<Option<u8>, ()> {
        if self.babble {
            return Ok(Some(0));
        }
        if let Some(left) = &mut self.read_fault_after {
            if *left == 0 {
                if self.more_read_faults == 0 {
                    self.read_fault_after = None;
                } else {
                    self.more_read_faults -= 1;
                }
                return Err(());
            }
            *left -= 1;
        }
        if self.rx.is_empty() {
            self.silence_us = self.silence_us.max(timeout_us);
        }
        Ok(self.rx.pop_front())
    }

    fn flush_rx(&mut self) -> Result<(), ()> {
        if self.failing_flushes > 0 {
            self.failing_flushes -= 1;
            return Err(());
        }
        self.rx.clear();
        self.rx.extend(self.late.drain(..));
        Ok(())
    }
}

fn bus(ids: &[u8]) -> DxlBus<Line> {
    let line = Line { servos: ids.iter().map(|&id| Servo::new(id)).collect(), ..Line::default() };
    DxlBus::new(line, BusConfig::default())
}

fn verified() -> BusPolicy {
    BusPolicy::VerifiedSyncWriteSafe(SyncWriteAllowed::after_bench_check())
}

fn positions(bus: &mut DxlBus<Line>, kind: SyncReadKind, ids: &[u8]) -> Vec<Result<u8, DxlError>> {
    let mut out = Vec::new();
    let good = bus
        .sync_read(kind, TelemetryBlock::LONG.0, TelemetryBlock::LONG.1, ids, &mut |index, item| {
            assert_eq!(index, out.len());
            out.push(item.map(|item| {
                assert_eq!(item.id, ids[index]);
                TelemetryBlock::parse(item.data).unwrap().position as u8
            }));
        })
        .unwrap();
    assert_eq!((out.len(), good), (ids.len(), out.iter().filter(|item| item.is_ok()).count()));
    out
}

#[test]
fn single_device_requests() {
    let mut bus = bus(&[1, 2]);
    assert_eq!(bus.ping(2), Ok((MODEL, 0x2e, Status(0))));
    bus.write(1, LED, &[1]).unwrap();
    let mut led = [0];
    bus.read(1, LED, &mut led).unwrap();
    assert_eq!(led, [1]);
    assert_eq!(bus.read(9, LED, &mut led), Err(DxlError::Timeout));
    for (status, alert) in [(0x07, false), (0x87, true)] {
        bus.serial.servos[0].refuse = status;
        assert_eq!(bus.write(1, LED, &[0]), Err(DxlError::Device { code: StatusCode::AccessRefused, alert }));
    }
    bus.serial.servos[1].garbled = true;
    assert_eq!(bus.read(2, LED, &mut led), Err(DxlError::CrcMismatch));
}

#[test]
fn no_error_hides_a_hardware_alert() {
    for (status, refused) in [(0x80, false), (0x87, true), (0x07, true)] {
        let alert = status == 0x80 || status == 0x87;
        let mut bus = bus(&[1, 2]);
        bus.serial.servos.iter_mut().for_each(|s| s.table[usize::from(TORQUE_ENABLE)] = 0);
        bus.serial.servos[0].read_status = status;
        let reply = bus.read(1, LED, &mut [0]);
        assert_eq!((reply.is_err(), reply.map_or_else(DxlError::has_hardware_alert, Status::alert)), (refused, alert), "{status:#x}");
        for kind in [SyncReadKind::Separate, SyncReadKind::Fast] {
            let mut seen = Vec::new();
            bus.sync_read(kind, LED, 1, &[1, 2], &mut |_, item| {
                seen.push((item.is_err(), item.map_or_else(DxlError::has_hardware_alert, |item| item.status.alert())));
            })
            .unwrap();
            assert_eq!(seen, [(refused, alert), (false, false)], "{status:#x} {kind:?}");
        }
        assert_eq!(bus.prepare_goal_safe(1).unwrap_err().has_hardware_alert(), alert, "{status:#x}");
        assert_eq!(bus.write(1, GOAL_POSITION, &[0; 4]), Err(DxlError::GoalNotPrepared));
        assert_eq!(bus.prepare_goal_safe(2), Ok(()));
    }
    assert!([DxlError::Timeout, DxlError::Serial, DxlError::UnexpectedReply].iter().all(|e| !e.has_hardware_alert()));
}

#[test]
fn a_benign_error_keeps_no_servo_from_its_goals() {
    let mut bus = torque_off(&[1, 2]);
    bus.serial.servos[0].read_status = 0x80;
    for (benign, errors, safe) in [(0, 1, false), (1, 1, true), (1, 0x21, false), (1, 4, false), (1, 0, true)] {
        bus.config.benign_errors = benign;
        bus.serial.servos[0].table[usize::from(HARDWARE_ERROR)] = errors;
        bus.serial.sent.clear();
        assert_eq!(bus.prepare_fleet_goal_safe(&[1, 2]), if safe { Ok(()) } else { Err(DxlError::HardwareAlert) }, "{benign} {errors:#x}");
        assert_eq!(bus.write(1, GOAL_POSITION, &[0; 4]).is_ok(), safe);
        // Asked once, and only if it matters.
        let asked = bus.serial.sent.iter().filter(|sent| sent.1 == READ && sent.2[0] == HARDWARE_ERROR as u8).count();
        assert_eq!(asked, usize::from(benign != 0));
    }
}

#[test]
fn broadcasts_that_change_anything_are_never_sent() {
    let mut bus = bus(&[1]);
    bus.config.policy = verified();
    assert_eq!(bus.write(BROADCAST, TORQUE_ENABLE, &[0]), Err(DxlError::BroadcastForbidden));
    assert_eq!(bus.reboot(BROADCAST), Err(DxlError::BroadcastForbidden));
    assert_eq!(bus.set_torque(253, false), Err(DxlError::InvalidId(253)));
    let summary = bus.emergency_stop(&[BROADCAST, 255]);
    assert!(summary.rejected.iter().eq([BROADCAST, 255]) && !summary.all_off());
    assert!(bus.serial.sent.is_empty());
}

#[test]
fn echo_and_noise_are_dropped() {
    for (echo, strip) in [(true, true), (true, false), (false, false)] {
        let mut bus = bus(&[1, 2, 3]);
        bus.serial.echo = echo;
        bus.config.strip_tx_echo = strip;
        bus.write(1, LED, &[1]).unwrap();
        for noise in [&[0x00, 0xff, 0xff][..], &[0xff, 0xff, 0xfd, 0x00, 0xfe]] {
            for kind in [SyncReadKind::Fast, SyncReadKind::Separate] {
                bus.serial.noise = noise.to_vec();
                assert_eq!(positions(&mut bus, kind, &[1, 2, 3]), [Ok(1), Ok(2), Ok(3)], "{echo} {strip} {kind:?}");
            }
        }
    }
    let mut bus = bus(&[1]);
    bus.config.strip_tx_echo = true;
    assert_eq!(bus.write(1, LED, &[1]), Err(DxlError::EchoMismatch));
}

#[test]
fn sync_reads_report_every_id() {
    let mut bus = bus(&[1, 2, 3, 4]);
    let ids = [1, 2, 3, 4];
    bus.serial.servos[1].garbled = true;
    let crc = Err(DxlError::CrcMismatch);
    assert_eq!(positions(&mut bus, SyncReadKind::Separate, &ids), [Ok(1), crc, Ok(3), Ok(4)]);
    bus.serial.servos[1].dead = true;
    let lost = Err(DxlError::Timeout);
    assert_eq!(positions(&mut bus, SyncReadKind::Separate, &ids), [Ok(1), lost, Ok(3), Ok(4)]);
    // A joined reply ends where a device keeps silent.
    assert_eq!(positions(&mut bus, SyncReadKind::Fast, &ids), [Ok(1), lost, lost, lost]);

    // Nor does a serial fault take back the blocks before it: 8 bytes, then 16 per device.
    let mut bus = self::bus(&ids);
    bus.ping(1).unwrap();
    bus.serial.read_fault_after = Some(8 + 2 * 16 + 5);
    let serial = Err(DxlError::Serial);
    assert_eq!(positions(&mut bus, SyncReadKind::Fast, &ids), [Ok(1), Ok(2), serial, serial]);

    // More replies than the receive buffer holds at once.
    let many: Vec<u8> = (0..60).collect();
    let mut bus = self::bus(&many);
    assert!(positions(&mut bus, SyncReadKind::Separate, &many).iter().all(Result::is_ok));
    assert_eq!(bus.sync_read(SyncReadKind::Fast, 124, 12, &many, &mut |_, _| ()), Err(DxlError::BufferTooSmall));
}

#[test]
fn goals_need_a_drive_mode_check() {
    let goal = 2048i32.to_le_bytes();
    let mut bus = bus(&[1]);
    let refused = Err(DxlError::GoalNotPrepared);
    for (addr, data) in [(GOAL_POSITION, &goal[..]), (GOAL_VELOCITY, &goal), (GOAL_CURRENT, &goal[..2]), (GOAL_PWM, &goal[..2]), (98, &goal), (224, &goal)] {
        assert_eq!(bus.write(1, addr, data), refused, "{addr}");
    }
    assert!(bus.serial.sent.is_empty());

    assert_eq!(bus.prepare_goal_safe(1), Err(DxlError::TorqueEnabled));
    bus.set_torque(1, false).unwrap();
    bus.serial.servos[0].table[usize::from(DRIVE_MODE)] = 0x0c;
    assert_eq!(bus.prepare_goal_safe(1), Err(DxlError::TorqueOnByGoalEnabled));
    assert_eq!(bus.write(1, GOAL_POSITION, &goal), refused);

    bus.write(1, DRIVE_MODE, &[4]).unwrap();
    bus.prepare_goal_safe(1).unwrap();
    bus.set_torque(1, true).unwrap();
    bus.write(1, GOAL_POSITION, &goal).unwrap();
    assert_eq!(bus.serial.servos[0].table[116..120], goal);

    // Whatever can undo the check asks for a new one.
    bus.write(1, DRIVE_MODE, &[4]).unwrap();
    assert_eq!(bus.write(1, GOAL_POSITION, &goal), refused);
    bus.set_torque(1, false).unwrap();
    bus.prepare_goal_safe(1).unwrap();
    bus.reboot(1).unwrap();
    assert_eq!(bus.write(1, GOAL_POSITION, &goal), refused);
}

fn torque_off(ids: &[u8]) -> DxlBus<Line> {
    let mut bus = bus(ids);
    for servo in &mut bus.serial.servos {
        servo.table[usize::from(TORQUE_ENABLE)] = 0;
    }
    bus
}

#[test]
fn a_secondary_id_blocks_goals() {
    let refused = Err(DxlError::GoalNotPrepared);
    for (secondary, active) in [(0, true), (1, true), (252, true), (253, false), (255, false)] {
        let mut bus = torque_off(&[1, 2]);
        bus.serial.servos[1].table[usize::from(SECONDARY_ID)] = secondary;
        bus.serial.servos[1].table[usize::from(DRIVE_MODE)] = if active { DRIVE_MODE_TORQUE_ON_BY_GOAL } else { 0 };
        bus.prepare_goal_safe(1).unwrap();
        let expected = if active { Err(DxlError::SecondaryIdActive(2)) } else { Ok(()) };
        // Servo 2 may obey the goals of servo 1, so the check of servo 1 falls too.
        assert_eq!(bus.prepare_goal_safe(2), expected, "{secondary}");
        assert_eq!(bus.write(1, GOAL_POSITION, &[0; 4]).is_err(), active);
        assert_eq!(bus.prepare_fleet_goal_safe(&[1, 2]), expected, "{secondary}");
        assert_eq!(bus.write(1, GOAL_POSITION, &[0; 4]).is_err(), active);
    }

    let mut bus = torque_off(&[1, 2]);
    assert_eq!(bus.prepare_fleet_goal_safe(&[]), Err(DxlError::InvalidRequest));
    bus.prepare_fleet_goal_safe(&[1, 2]).unwrap();
    bus.write(2, GOAL_POSITION, &[0; 4]).unwrap();
    bus.write(2, SECONDARY_ID, &[1]).unwrap();
    assert_eq!(bus.write(1, GOAL_POSITION, &[0; 4]), refused);
    // One silent servo holds back the whole fleet.
    assert_eq!(bus.prepare_fleet_goal_safe(&[1, 3]), Err(DxlError::Timeout));
    assert_eq!(bus.write(1, GOAL_POSITION, &[0; 4]), refused);
}

#[test]
fn a_late_reply_is_not_taken_for_a_new_one() {
    let mut bus = bus(&[1]);
    let mut value = [0];
    bus.serial.servos[0].dead = true;
    assert_eq!(bus.read(1, LED, &mut value), Err(DxlError::Timeout));
    bus.serial.servos[0].dead = false;
    // Says 0, as if torque were off.
    bus.serial.late = status(1, 0, &[0]);
    assert_eq!(bus.prepare_goal_safe(1), Err(DxlError::TorqueEnabled));

    // A device skipped in a Sync Read may still answer.
    let mut bus = self::bus(&[1, 2]);
    bus.serial.servos[0].dead = true;
    positions(&mut bus, SyncReadKind::Separate, &[1, 2]);
    bus.serial.servos[0].dead = false;
    bus.serial.late = status(1, 0, &[0]);
    assert_eq!(bus.prepare_goal_safe(1), Err(DxlError::TorqueEnabled));
}

#[test]
fn a_sync_read_that_took_a_late_reply_leaves_the_line_dirty() {
    // The late reply is a write acknowledgement of servo 1, or a stray one of servo 3.
    for (late, expected) in [(status(1, 0, &[]), Err(DxlError::UnexpectedReply)), (status(3, 0, &[0]), Ok(()))] {
        let mut bus = bus(&[1, 2]);
        bus.ping(1).unwrap();
        bus.serial.late = late;
        bus.serial.servos[0].dead = expected.is_err();
        let mut items = Vec::new();
        bus.sync_read(SyncReadKind::Separate, LED, 1, &[1], &mut |_, item| items.push(item.map(|_| ()))).unwrap();
        assert_eq!(items, [expected]);
        bus.serial.servos[0].dead = false;
        // The LED reply comes only now. It says 0, as if torque were off.
        bus.serial.late = status(1, 0, &[0]);
        assert_eq!(bus.prepare_goal_safe(1), Err(DxlError::TorqueEnabled));
        assert_eq!(bus.write(1, GOAL_POSITION, &[0; 4]), Err(DxlError::GoalNotPrepared));
    }
}

#[test]
fn a_line_that_is_never_quiet() {
    let mut bus = bus(&[1, 2]);
    bus.serial.babble = true;
    assert_eq!(bus.prepare_goal_safe(1), Err(DxlError::BusNoisy));
    assert_eq!(bus.set_torque(1, true), Err(DxlError::BusNoisy));
    assert!(bus.serial.sent.is_empty());
    // The stop is sent all the same, but nothing is taken as proof.
    let summary = bus.emergency_stop(&[1, 2]);
    assert!(summary.confirmed_off.is_empty() && summary.read_faults == summary.requested);
    assert!(bus.serial.sent.iter().map(|(id, instruction, _)| (*id, *instruction)).eq([(1, WRITE), (2, WRITE)].repeat(3)));
    assert!(bus.serial.servos.iter().all(|servo| servo.torque() == 0));
}

#[test]
fn access_to_the_serial_line_withdraws_all_permissions() {
    let mut bus = torque_off(&[1]);
    bus.config.policy = verified();
    bus.prepare_goal_safe(1).unwrap();
    let mut other = Servo::new(1);
    other.table[usize::from(DRIVE_MODE)] = DRIVE_MODE_TORQUE_ON_BY_GOAL;
    *bus.serial_mut() = Line { servos: std::vec![other], late: status(1, 0, &[0]), ..Line::default() };
    assert_eq!(bus.write(1, GOAL_POSITION, &[0; 4]), Err(DxlError::GoalNotPrepared));
    assert_eq!(bus.sync_write(LED, 1, &[1], &[1]), Err(DxlError::SyncWriteForbidden));
    assert_eq!(bus.prepare_goal_safe(1), Err(DxlError::TorqueEnabled));
    bus.config.benign_errors = SUPPLY_ERROR;
    bus.serial_mut();
    assert_eq!(bus.config.benign_errors, 0);
}

#[test]
fn an_unreadable_drive_mode_blocks_goals() {
    /// Answers the torque read, then nothing.
    struct Once(Line, bool);
    impl HalfDuplexSerial for Once {
        type Error = ();
        fn write_all(&mut self, bytes: &[u8]) -> Result<(), ()> {
            if !std::mem::replace(&mut self.1, true) { self.0.write_all(bytes) } else { Ok(()) }
        }
        fn read_byte_timeout(&mut self, timeout_us: u32) -> Result<Option<u8>, ()> {
            self.0.read_byte_timeout(timeout_us)
        }
        fn flush_rx(&mut self) -> Result<(), ()> {
            self.0.flush_rx()
        }
    }
    let mut servo = Servo::new(1);
    servo.table[usize::from(TORQUE_ENABLE)] = 0;
    let line = Line { servos: std::vec![servo], ..Line::default() };
    let mut bus = DxlBus::new(Once(line, false), BusConfig::default());
    assert_eq!(bus.prepare_goal_safe(1), Err(DxlError::TorqueOnByGoalEnabled));
    assert_eq!(bus.write(1, GOAL_POSITION, &[0; 4]), Err(DxlError::GoalNotPrepared));
}

#[test]
fn sync_write_needs_the_policy() {
    let mut bus = bus(&[1, 2]);
    assert_eq!(bus.sync_write(LED, 1, &[1, 2], &[1, 1]), Err(DxlError::SyncWriteForbidden));
    assert!(bus.serial.sent.is_empty());
    bus.config.policy = verified();
    bus.sync_write(LED, 1, &[1, 2], &[1, 1]).unwrap();
    assert!(bus.serial.servos.iter().all(|s| s.table[usize::from(LED)] == 1));
    assert_eq!(bus.sync_write(LED, 1, &[1, 2], &[1]), Err(DxlError::InvalidRequest));
    assert_eq!(bus.sync_write(LED, 0, &[1, 2], &[]), Err(DxlError::InvalidRequest));

    bus.set_torque(1, false).unwrap();
    bus.prepare_goal_safe(1).unwrap();
    assert_eq!(bus.sync_write(GOAL_POSITION, 4, &[1, 2], &[0; 8]), Err(DxlError::GoalNotPrepared));
    bus.sync_write(GOAL_POSITION, 4, &[1], &[0; 4]).unwrap();
}

#[test]
fn emergency_stop_reaches_every_servo() {
    let mut bus = bus(&[1, 2, 3, 4, 5]);
    bus.serial.servos[0].dead = true;
    bus.serial.servos[2].refuse = 1;
    bus.serial.servos[3].garbled = true;
    let summary = bus.emergency_stop(&[1, 2, 3, 4, 5, 253]);
    assert!(!summary.all_off());
    assert!(summary.requested.iter().eq([1, 2, 3, 4, 5]));
    assert!(summary.rejected.iter().eq([253]));
    assert!(summary.confirmed_off.iter().eq([2, 5]));
    assert!(summary.still_on.iter().eq([3]));
    assert!(summary.write_faults.iter().eq([1, 3, 4]));
    assert!(summary.read_faults.iter().eq([1, 4]));
    let torque: Vec<u8> = bus.serial.servos.iter().map(Servo::torque).collect();
    assert_eq!(torque, [1, 0, 1, 0, 0]);
    // Each servo is addressed by itself, and all are written before the first read-back.
    let sent = &bus.serial.sent;
    assert!(sent.iter().all(|(id, instruction, _)| *id != BROADCAST && [READ, WRITE].contains(instruction)));
    assert!(sent[..5].iter().map(|(id, instruction, _)| (*id, *instruction)).eq((1..=5).map(|id| (id, WRITE))));
    assert_eq!(sent[0].2, [64, 0, 0]);

    let mut bus = self::bus(&[1, 2]);
    let summary = bus.emergency_stop(&[1, 2, 1]);
    assert!(summary.all_off() && summary.write_faults.is_empty() && bus.serial.sent.len() == 4);
    assert!(!bus.emergency_stop(&[]).all_off());
}

#[test]
fn verified_emergency_stop_uses_sync_write_first() {
    let mut bus = bus(&[1, 2]);
    bus.config.policy = verified();
    assert!(bus.emergency_stop(&[1, 2]).all_off());
    let sent: Vec<u8> = bus.serial.sent.iter().map(|(_, instruction, _)| *instruction).collect();
    assert_eq!(sent, [SYNC_WRITE, SYNC_WRITE, SYNC_WRITE, READ, READ]);

    // If none of them could be sent, each servo is written before the first read-back.
    for (failing, instructions) in [(3, &[WRITE, WRITE, READ, READ][..]), (2, &[SYNC_WRITE, READ, READ])] {
        let mut bus = self::bus(&[1, 2]);
        bus.config.policy = verified();
        bus.serial.failing_writes = failing;
        let summary = bus.emergency_stop(&[1, 2]);
        assert!(summary.all_off() && summary.write_faults == summary.requested);
        assert!(bus.serial.sent.iter().map(|(_, instruction, _)| instruction).eq(instructions));
    }
}

#[test]
fn emergency_stop_is_sent_even_if_the_receiver_cannot_be_cleared() {
    for (policy, echo) in [(BusPolicy::default(), false), (BusPolicy::default(), true), (verified(), false), (verified(), true)] {
        let mut bus = bus(&[1, 2]);
        bus.ping(1).unwrap();
        bus.serial.sent.clear();
        bus.config.policy = policy;
        bus.config.strip_tx_echo = echo;
        bus.serial.echo = echo;
        bus.serial.failing_flushes = usize::MAX;
        assert_eq!(bus.set_torque(1, true), Err(DxlError::Serial));
        assert!(bus.serial.sent.is_empty());

        let summary = bus.emergency_stop(&[1, 2]);
        assert!(bus.serial.servos.iter().all(|servo| servo.torque() == 0));
        assert!(summary.write_faults == summary.requested && summary.read_faults == summary.requested);
        assert!(summary.confirmed_off.is_empty() && !summary.all_off());
        let synced = if policy == verified() { 3 } else { 0 };
        let sent = bus.serial.sent.iter().map(|(id, instruction, _)| (*id, *instruction));
        assert!(sent.eq([(BROADCAST, SYNC_WRITE)].repeat(synced).into_iter().chain([(1, WRITE), (2, WRITE)].repeat(3))));
        // Every acknowledgement was awaited, so none could collide with the next frame.
        assert!(bus.serial.rx.is_empty());

        // Once the receiver works again, the read-backs confirm the stop.
        bus.serial.failing_flushes = 1;
        let summary = bus.emergency_stop(&[1, 2]);
        assert!(summary.all_off() && !summary.write_faults.is_empty() && summary.read_faults.is_empty());
    }
}

#[test]
fn an_old_acknowledgement_does_not_let_the_next_stop_collide() {
    for (echo, read_fault_after) in [(false, None), (true, None), (false, Some(3)), (false, Some(14))] {
        let mut bus = bus(&[1, 2]);
        bus.config.strip_tx_echo = echo;
        bus.serial.echo = echo;
        bus.serial.failing_flushes = usize::MAX;
        bus.serial.read_fault_after = read_fault_after;
        let old = status(1, 0, &[]);
        bus.serial.rx.extend(&old);
        let summary = bus.emergency_stop(&[1, 2]);
        assert!(bus.serial.servos.iter().all(|servo| servo.torque() == 0));
        assert!(summary.write_faults == summary.requested && summary.confirmed_off.is_empty());
        assert!(bus.serial.sent.iter().map(|(id, ..)| *id).eq([1, 2, 1, 2, 1, 2]));
        // Each later stop left on an empty line that had been silent for a whole reply timeout.
        assert_eq!(bus.serial.before_send[0], (old.len(), 0));
        assert_eq!(bus.serial.before_send[1..], [(0, bus.config.reply_timeout_us); 5]);
    }
}

/// A time that is asked for right before a request must not grow old while the line settles.
#[test]
fn a_request_leaves_at_once_after_the_line_has_settled() {
    let mut bus = bus(&[1]);
    bus.serial.rx.extend(status(1, 0, &[]));
    // A new bus does not know what is still on its way.
    assert_eq!(bus.settled_at_us(), Ok(None), "this line has no clock");
    assert_eq!(std::mem::take(&mut bus.serial.silence_us), bus.config.reply_timeout_us, "it waited here");
    bus.set_torque(1, true).unwrap();
    assert_eq!(bus.serial.before_send, [(0, 0)]);
}

#[test]
fn emergency_stop_ends_when_reads_keep_failing_after_a_byte() {
    let mut bus = bus(&[1, 2]);
    bus.serial.failing_flushes = usize::MAX;
    bus.serial.rx.push_back(0);
    bus.serial.read_fault_after = Some(1);
    bus.serial.more_read_faults = 1000;
    let summary = bus.emergency_stop(&[1, 2]);
    assert!(bus.serial.servos.iter().all(|servo| servo.torque() == 0));
    assert!(summary.write_faults == summary.requested && summary.confirmed_off.is_empty());
    assert!(bus.serial.sent.iter().map(|(id, ..)| *id).eq([1, 2, 1, 2, 1, 2]));
    // 32 faults end each of the six waits, even the first, where a byte used some of the budget.
    assert_eq!(bus.serial.more_read_faults, 1000 - 6 * 32);
}

/// An overload, say, takes a servo's torque until it restarts. What it then makes of the write does not matter.
#[test]
fn a_servo_that_has_shut_itself_down_counts_as_off() {
    for refuse in [0, 0x80, 0x81, 0x87, 1, 7] {
        let mut bus = torque_off(&[1, 2]);
        let servo = &mut bus.serial.servos[0];
        (servo.read_status, servo.refuse, servo.table[usize::from(HARDWARE_ERROR)]) = (0x80, refuse, 0x20);
        let summary = bus.emergency_stop(&[1, 2]);
        assert!(summary.all_off() && summary.still_on.is_empty(), "{refuse:#x}");
        assert_eq!(summary.write_faults.contains(1), refuse & 0x7f != 0);
        assert_eq!(bus.confirm_torque_off(1), Ok(true), "{refuse:#x}");
        // One that refuses and has its torque is never called off.
        bus.serial.servos[0].table[usize::from(TORQUE_ENABLE)] = 1;
        let is_refused = refuse != 0;
        assert_eq!((bus.confirm_torque_off(1), bus.emergency_stop(&[1, 2]).all_off()), (Ok(!is_refused), !is_refused), "{refuse:#x}");
    }
}

#[test]
fn one_servo_is_asked_again_with_two_packets_at_most() {
    let mut bus = torque_off(&[1, 2]);
    bus.prepare_fleet_goal_safe(&[1, 2]).unwrap();
    bus.set_torque(1, true).unwrap();
    bus.serial.sent.clear();
    assert_eq!(bus.confirm_torque_off(1), Ok(true));
    assert!(bus.serial.sent.iter().map(|(id, instruction, _)| (*id, *instruction)).eq([(1, WRITE), (1, READ)]));
    assert_eq!(bus.write(1, GOAL_POSITION, &[0; 4]), Err(DxlError::GoalNotPrepared));
    bus.serial.servos[0].dead = true;
    bus.serial.sent.clear();
    assert_eq!((bus.confirm_torque_off(1), bus.serial.sent.len()), (Err(DxlError::Timeout), 1));
    for id in [BROADCAST, 253] {
        assert!(bus.confirm_torque_off(id).is_err());
    }
    assert_eq!(bus.serial.sent.len(), 1);
}

#[test]
fn emergency_stop_asks_for_new_goal_checks() {
    let mut bus = torque_off(&[1, 2]);
    bus.prepare_fleet_goal_safe(&[1, 2]).unwrap();
    assert!(bus.emergency_stop(&[1]).all_off());
    for id in [1, 2] {
        assert_eq!(bus.write(id, GOAL_POSITION, &[0; 4]), Err(DxlError::GoalNotPrepared));
    }
}

#[test]
fn goal_ranges() {
    for (addr, len, goal) in [(99, 1, false), (99, 2, true), (107, 1, true), (108, 8, false), (108, 9, true), (119, 1, true), (120, 48, false), (120, 49, true)] {
        assert_eq!(may_write_goal(addr, len), goal, "{addr} {len}");
    }
    assert!(may_write_goal(u16::MAX, 1) && may_change_identity(u16::MAX, 1));
    assert!(!may_write_goal(GOAL_POSITION, 0) && !may_change_identity(ID, 0));
}

// ---- Units ----

#[test]
fn angles_and_steps() {
    use core::f32::consts::{FRAC_PI_2, PI};
    assert_eq!(radians_to_steps(0.0, 0, 4095), Some(2048));
    assert_eq!(radians_to_steps(FRAC_PI_2, 0, 4095), Some(3072));
    assert_eq!(radians_to_steps(-FRAC_PI_2, 0, 4095), Some(1024));
    assert_eq!(radians_to_steps(PI, 0, 4095), Some(4095));
    assert_eq!(radians_to_steps(-1e30, 100, 200), Some(100));
    assert_eq!(radians_to_steps(f32::NAN, 0, 4095), None);
    assert_eq!(radians_to_steps(f32::INFINITY, 0, 4095), None);
    assert_eq!(radians_to_steps(0.0, 5, 4), None);
    for steps in 0..4096 {
        assert_eq!(radians_to_steps(steps_to_radians(steps), 0, 4095), Some(steps));
    }
}

#[test]
fn telemetry_blocks() {
    let long = hex("FE FF 9C FF FF FF FF FF 00 08 00 00");
    let block = TelemetryBlock { pwm: Some(-2), current_ma: -100, velocity: -1, position: 2048 };
    assert_eq!(TelemetryBlock::parse(&long), Some(block));
    assert_eq!(TelemetryBlock::parse(&long[2..]), Some(TelemetryBlock { pwm: None, ..block }));
    assert_eq!(TelemetryBlock::parse(&long[1..]), None);
}
