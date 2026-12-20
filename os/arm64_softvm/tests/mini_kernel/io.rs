use super::asm::*;
use crate::test_asm::{Transfer::*, *};
use alloc::{vec, vec::Vec};
use makepad_os_arm64_softvm::{
    bus::*, dev::{fuse_wire::{init_flags, op}, psci, virtio_console::ctrl, virtio_mmio::{reg, status, *}},
    RAM_BASE,
};

const RINGS: u64 = RAM_BASE + 0x80000;
const REPLY: u64 = RAM_BASE + 0xc0000;
const FRAME: u64 = REPLY + 4096;
const CTRL: u64 = FRAME + 4096;
const RING_SIZE: u64 = 8;

struct Device {
    base: u64,
    rings: u64,
    published: [u16; 6],
}
impl Device {
    fn start(c: &mut Code, base: u64, rings: u64, count: usize, id: u32) -> Self {
        for (reg, expected) in [(reg::MAGIC, MMIO_MAGIC), (reg::VERSION, 2), (reg::DEVICE_ID, id)] {
            c.read(base + reg, LdrW, 8);
            c.expect(8, expected.into());
        }
        let driver = status::ACKNOWLEDGE | status::DRIVER;
        c.write(base + reg::STATUS, StrW, driver.into());
        for sel in 0..2 {
            c.write(base + reg::DEVICE_FEATURES_SEL, StrW, sel);
            c.read(base + reg::DEVICE_FEATURES, LdrW, 8);
            c.write(base + reg::DRIVER_FEATURES_SEL, StrW, sel);
            c.store(base + reg::DRIVER_FEATURES, StrW, 8);
        }
        let accepted = driver | status::FEATURES_OK;
        c.write(base + reg::STATUS, StrW, accepted.into());
        c.read(base + reg::STATUS, LdrW, 8);
        c.expect(8, accepted.into());
        for q in 0..count {
            let addr = rings + q as u64 * 0x3000;
            c.write(base + reg::QUEUE_SEL, StrW, q as u64);
            c.write(base + reg::QUEUE_NUM, StrW, RING_SIZE);
            for (off, value) in [(reg::QUEUE_DESC_LOW, addr), (reg::QUEUE_DRIVER_LOW, addr + 4096),
                (reg::QUEUE_DEVICE_LOW, addr + 8192)] {
                c.write(base + off, StrW, value);
                c.write(base + off + 4, StrW, 0);
            }
            c.write(base + reg::QUEUE_READY, StrW, 1);
        }
        c.write(base + reg::STATUS, StrW, (accepted | status::DRIVER_OK).into());
        Self { base, rings, published: [0; 6] }
    }

    /// The guest uses head zero for each chain. A new chain reuses its
    /// descriptors only after the previous used entry has been checked.
    fn submit(&mut self, c: &mut Code, queue: usize, buffers: &[(u64, u32, bool)], synchronous: bool) {
        let q = self.rings + queue as u64 * 0x3000;
        for (i, &(addr, len, writable)) in buffers.iter().enumerate() {
            let desc = q + 16 * i as u64;
            let next = i + 1 < buffers.len();
            let flags = u64::from(next) | u64::from(writable) << 1;
            c.write(desc, StrX, addr);
            c.write(desc + 8, StrW, len.into());
            c.write(desc + 12, Strh, flags);
            c.write(desc + 14, Strh, if next { i as u64 + 1 } else { 0 });
        }
        let seq = &mut self.published[queue];
        c.write(q + 4096 + 4 + 2 * (u64::from(*seq) % RING_SIZE), Strh, 0);
        *seq += 1;
        c.write(q + 4096 + 2, Strh, u64::from(*seq));
        c.write(self.base + reg::QUEUE_NOTIFY, StrW, queue as u64);
        if synchronous {
            c.read(q + 8192 + 2, Ldrh, 8);
            c.expect(8, u64::from(*seq));
        }
    }

    fn ctrl(&mut self, c: &mut Code, data: &mut Data, port: u32, event: u16) {
        let msg = [port.to_le_bytes().as_slice(), &event.to_le_bytes(), &1u16.to_le_bytes()].concat();
        self.submit(c, 3, &[(data.add(&msg), 8, false)], true);
    }
    fn expect_control(&mut self, c: &mut Code, port: u32, event: u16) {
        self.submit(c, 2, &[(CTRL, 64, true)], true);
        c.read(CTRL, LdrW, 8);
        c.expect(8, port.into());
        c.read(CTRL + 4, Ldrh, 8);
        c.expect(8, event.into());
    }
}

struct Fuse<'a> {
    data: &'a mut Data,
    dev: Device,
    unique: u64,
}

impl Fuse<'_> {
    /// Each request and its response are exchanged over the request queue.
    /// Slots in patch are populated by guest stores from earlier FUSE replies.
    fn request(&mut self, c: &mut Code, opcode: u32, node: u64, body: &[u8], patch: &[(u64, u8)], errno: i32) {
        self.unique += 1;
        let mut req = vec![0; 40];
        req[..4].copy_from_slice(&((40 + body.len()) as u32).to_le_bytes());
        req[4..8].copy_from_slice(&opcode.to_le_bytes());
        req[8..16].copy_from_slice(&self.unique.to_le_bytes());
        req[16..24].copy_from_slice(&node.to_le_bytes());
        req.extend_from_slice(body);
        let addr = self.data.add(&req);
        for &(off, reg) in patch { c.store(addr + off, StrX, reg); }
        self.dev.submit(c, 1, &[(addr, req.len() as u32, false), (REPLY, 4096, true)], true);
        c.read(REPLY + 8, LdrX, 8);
        c.expect(8, self.unique);
        c.read(REPLY + 4, LdrW, 8);
        c.expect(8, errno as u32 as u64);
    }
}

fn io_body(n: usize) -> Vec<u8> {
    let mut body = vec![0; 40];
    body[16..20].copy_from_slice(&(n as u32).to_le_bytes());
    body
}

fn exclusive_create(name: &[u8]) -> Vec<u8> {
    let mut body = vec![0; 16];
    body[..4].copy_from_slice(&(2u32 | 0x80).to_le_bytes()); // O_RDWR | O_EXCL
    body[4..8].copy_from_slice(&0o644u32.to_le_bytes());
    body.extend_from_slice(name);
    body.push(0);
    body
}

pub fn devices(c: &mut Code, data: &mut Data) {
    let mut cons = Device::start(c, VIRTIO_CONSOLE_BASE, RINGS, 6, VIRTIO_ID_CONSOLE);
    cons.ctrl(c, data, 0, ctrl::DEVICE_READY);
    for port in [0, 1] { cons.expect_control(c, port, ctrl::DEVICE_ADD); }
    for (port, event) in [(0, ctrl::CONSOLE_PORT), (1, ctrl::PORT_NAME)] {
        cons.ctrl(c, data, port, ctrl::PORT_READY);
        cons.expect_control(c, port, event);
        cons.expect_control(c, port, ctrl::PORT_OPEN);
        cons.ctrl(c, data, port, ctrl::PORT_OPEN);
    }
    cons.submit(c, 1, &[(data.add(HVC0), HVC0.len() as u32, false)], true);
    let frame = data.add(&(0..=255).collect::<Vec<u8>>());
    cons.submit(c, 5, &[(frame, 256, false)], true);
    let mut fs = Fuse { data, dev: Device::start(c, VIRTIO_FS_BASE, RINGS + 0x18000, 2, VIRTIO_ID_FS), unique: 0 };
    let init = [7u32, 31, 4096, init_flags::DO_READDIRPLUS].map(u32::to_le_bytes).concat();
    fs.request(c, op::INIT, 0, &init, &[], 0);
    c.read(REPLY + 20, LdrW, 8);
    c.expect(8, 31);
    fs.request(c, op::LOOKUP, 1, b"file\0", &[], 0);
    c.read(REPLY + 16, LdrX, 8);
    c.expect(8, 0); // Cacheable negative entry_out
    let create = exclusive_create(b"file");
    fs.request(c, op::CREATE, 1, &create, &[], 0);
    c.read(REPLY + 16, LdrX, 21);
    c.read(REPLY + 144, LdrX, 22);
    fs.request(c, op::CREATE, 1, &create, &[], -17);
    fs.request(c, op::LOOKUP, 1, b"file\0", &[], 0);
    c.read(REPLY + 16, LdrX, 8);
    c.cmp(8, 21);
    c.branch(Relative::Cond(1), c.fail);
    let mut write = io_body(CONTENT.len());
    write.extend_from_slice(CONTENT);
    fs.request(c, op::WRITE, 0, &write, &[(16, 21), (40, 22)], 0);
    c.read(REPLY + 16, LdrW, 8);
    c.expect(8, CONTENT.len() as u64);
    fs.request(c, op::OPENDIR, 1, &[0; 8], &[], 0);
    c.read(REPLY + 16, LdrX, 23);

    // Checkpoint rendezvous. RX is posted, the guest has two open handles
    // and only the host's eventual port-1 echo can assert SPI 48.
    c.emit(daifset(2));
    cons.submit(c, 4, &[(FRAME, 256, true)], false);
    c.write(VIRTIO_CONSOLE_BASE + reg::INTERRUPT_ACK, StrW, 3);
    c.write(GICD_BASE + 0x104, StrW, 1 << (VIRTIO_CONSOLE_IRQ - 32));
    c.emit(WFI);
    c.read(RINGS + 4 * 0x3000 + 8192 + 2, Ldrh, 8);
    c.expect(8, 1);
    // Compare every byte, including NUL and 0xff, inside the guest.
    c.imm(1, FRAME);
    c.imm(2, 0);
    let next = c.label();
    c.bind(next);
    c.emit(scaled(Ldrb, 3, 1, 0));
    c.cmp(3, 2);
    c.branch(Relative::Cond(1), c.fail);
    c.add(1, 1, 1);
    c.add(2, 2, 1);
    c.emit(add_imm(Width::X, AddSub::Subs, 31, 2, 256, false));
    c.branch(Relative::Cond(1), next);

    fs.request(c, op::READ, 0, &io_body(CONTENT.len()), &[(16, 21), (40, 22)], 0);
    c.read(REPLY, LdrW, 8);
    c.expect(8, CONTENT.len() as u64 + 16);
    for (i, &byte) in CONTENT.iter().enumerate() {
        c.read(REPLY + 16 + i as u64, Ldrb, 8);
        c.expect(8, byte.into());
    }
    let mut rename = vec![0; 16];
    rename[..8].copy_from_slice(&1u64.to_le_bytes());
    rename.extend_from_slice(b"file\0done\0");
    fs.request(c, op::RENAME2, 1, &rename, &[], 0);
    fs.request(c, op::CREATE, 1, &exclusive_create(b"tmp"), &[], 0);
    c.read(REPLY + 16, LdrX, 19);
    c.read(REPLY + 144, LdrX, 20);
    fs.request(c, op::RELEASE, 0, &[0; 24], &[(16, 19), (40, 20)], 0);
    fs.request(c, op::UNLINK, 1, b"tmp\0", &[], 0);
    fs.request(c, op::LOOKUP, 1, b"tmp\0", &[], 0);
    c.read(REPLY + 16, LdrX, 8);
    c.expect(8, 0);
    fs.request(c, op::READDIRPLUS, 1, &io_body(1024), &[(40, 23)], 0);
    // "." and ".." each occupy 128-byte entry_out + 32-byte dirent.
    let entry = REPLY + 16 + 2 * 160;
    c.read(entry, LdrX, 8);
    c.cmp(8, 21);
    c.branch(Relative::Cond(1), c.fail);
    c.read(entry + 128 + 24, LdrW, 8);
    c.expect(8, u32::from_le_bytes(*b"done").into());
    c.imm(0, psci::PSCI_SYSTEM_OFF.into());
    c.emit(exception(Exception::Hvc, 0));
}
